//! `floptle run`: does the project work?
//!
//! Runs a project's scripts and physics for a bounded stretch of simulated
//! time, with no window and no GPU, and reports what happened. `floptle
//! check` proves the files load; this proves the game runs without raising,
//! and it runs in CI.
//!
//! It is the editor's own play loop. `Editor::play_step` is the whole of Play
//! mode (the scene-transition queue, script hot-reload, the frame pass, the
//! fixed-rate tick pass, physics, the script host's command queues) and it
//! touches neither the GPU nor egui. So this verb opens the project the way
//! the editor opens it, presses Play, and calls the same function the frame
//! loop calls, with a fixed `dt`.
//!
//! Time is fixed. `--seconds` and `--frames` are converted to a whole number
//! of steps at a fixed `dt`, never read off the wall clock, so two runs of the
//! same project give the same answer. A bug that only appears at a particular
//! frame rate will not appear here.
//!
//! No rendering, so nothing that depends on a drawn frame happens. Models are
//! not registered (`import_model` bails without a GPU), so anything reading
//! back a rendered mesh sees nothing. Physics is unaffected, since a mesh
//! collider's triangles are read from the file, and so are scripts, input
//! actions, terrain and the tick pass.
//!
//! No input but what a script simulates. Every key reads as up and every
//! action as inactive, so a project whose `start` waits for a press sits still
//! and reports nothing wrong. "No errors" from this verb means "nothing
//! raised", not "the game is good". A test harness presses keys, mouse buttons
//! and named actions with `input.simulate`, and each frame opens and closes its
//! input the way the windowed frame does, so a press is `justPressed` for one
//! frame, as it is for a player.
//!
//! `perf.counts()` is honest about the same gap. `scripts` and `physics` are
//! real numbers here; `draws`, `instances`, `lights`, `nodes` and the rest of
//! the render-gather counts stay `0`, since there is no gather to have counted
//! them. A project asserting a script or physics budget in CI gets a real
//! answer from `run`; one asserting on draw calls or light counts wants
//! `floptle shot` or `--play`.
//!
//! `--timing` is the one thing here that is a wall clock. It changes nothing
//! about how far the run goes or what it answers; it reports what the steps
//! cost, as a distribution of real milliseconds per step, p50/p95/p99/max. A
//! distribution rather than a mean, because a mean cannot tell a steady frame
//! from one that is fine four times out of five and stalls on the fifth, and
//! a collector pause is exactly that shape.
//!
//! Inside the measurement is the engine's frame: world streaming and
//! `play_step`. The runner's own bookkeeping (draining the log, folding the
//! profiler) is outside it, and so is anything a window would do: no render,
//! no present, no vsync. A step here is the CPU half of a frame.

use std::path::Path;

use crate::console::ConsoleState;

/// The fixed step. The engine's gameplay tick is 60 Hz and a script's `update`
/// runs once per frame, so one step per tick is the cadence that makes
/// Where in a run the `--alloc` window sits.
///
/// Not the first frames: opening a project builds the world, and a frame that
/// is building is not the frame anybody is asking about. Not the last, either,
/// so the collector is running normally again before the run ends.
struct AllocWindow {
    start: u32,
    end: u32,
    at: std::cell::Cell<usize>,
}

impl AllocWindow {
    /// The shortest span with room for a warm-up, a window and a tail.
    ///
    /// Below this there is nowhere to put a window that measures a settled
    /// frame, and a window of one or two frames measures noise. Refusing is
    /// the point: a number that quietly described the opening frames of a run
    /// would be worse than no number.
    const MIN_SPAN: u32 = 12;

    fn plan(asked: u32) -> Option<Self> {
        if asked < Self::MIN_SPAN {
            return None;
        }
        let start = asked / 4;
        let end = start + asked / 2;
        debug_assert!(start >= 1 && end > start && end < asked);
        Some(Self { start, end, at: std::cell::Cell::new(0) })
    }

    fn frames(&self) -> u32 {
        self.end - self.start
    }
}

/// `--frames` and `--seconds` mean the same thing at the same rate.
///
/// Shared with `shot --after`, so the two verbs step the world at one rate and a
/// picture taken after thirty seconds is thirty seconds of the same simulation
/// `run` would have reported.
pub(crate) const DT: f32 = 1.0 / 60.0;

/// How fast frames are stepped (`--fps`), and how unevenly
/// (`--frame-jitter`): what a display at that rate would hand the game.
///
/// Fixed ticks keep their own rate whatever this is, so at 144 a tick lands
/// every two or three frames and `update`, `lateUpdate` and the interpolated
/// transforms run between them, which is where a camera that jitters only on
/// a fast monitor jitters. The jitter is a deterministic function of `--seed`
/// and the frame number, so an uneven run is still the same run twice.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pace {
    pub(crate) fps: f32,
    /// Each frame's time varies by up to this many milliseconds either way.
    pub(crate) jitter_ms: f32,
    pub(crate) seed: u32,
}

impl Default for Pace {
    fn default() -> Self {
        Self { fps: 1.0 / DT, jitter_ms: 0.0, seed: 0 }
    }
}

impl Pace {
    /// The time of frame `n`, in seconds.
    pub(crate) fn dt(&self, n: u32) -> f32 {
        let base = 1.0 / self.fps.max(1.0);
        if self.jitter_ms <= 0.0 {
            return base;
        }
        // splitmix64 of (seed, frame): an even spread in -1..1.
        let mut z = ((self.seed as u64) << 32 | n as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let u = (z >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0;
        (base + self.jitter_ms / 1000.0 * u as f32).max(base * 0.1)
    }
}

/// How long to run for.
pub(crate) enum Span {
    Frames(u32),
    Seconds(f32),
}

impl Span {
    /// Frames to step at `fps`.
    pub(crate) fn steps(&self, fps: f32) -> u32 {
        match self {
            Span::Frames(n) => *n,
            // Rounded, and never zero: `--seconds 0.001` asking for no
            // simulation at all would be a confusing way to spell `check`.
            Span::Seconds(t) => ((t * fps).round() as i64).clamp(1, u32::MAX as i64) as u32,
        }
    }
}

/// What the steps cost, in real milliseconds.
///
/// Built from every sample rather than kept as a running mean, because the
/// percentiles are the point: a run with 2415 frames out of ~5100 over 8 ms
/// is one a mean reports as comfortable.
///
/// A paused step is not a sample. A session held at the start of Play while
/// the terrain worker builds the ground steps with `dt = 0`; those steps are
/// cheap and not gameplay, and counting them would answer "what does a frame
/// of this game cost" with a distribution a third of which is the loading
/// screen. The hold ends when the terrain does, so two runs of one project
/// would pause for different numbers of steps and put their p95 at different
/// points of the real workload.
///
/// So the paused ones are counted and excluded, and the count is reported: a
/// caller who sees 400 of 900 steps excluded has learned something true about
/// the run.
struct Timing {
    /// One entry per step that advanced the session clock, in the order they ran.
    samples: Vec<f32>,
    /// Steps that were taken without the clock moving. Reported, never averaged in.
    paused: u32,
    /// Per profiler bucket, one entry per simulating step: what the step was
    /// made of, so "the engine got slower" and "my script got slower" read
    /// differently.
    buckets: Vec<Vec<f32>>,
    /// Per script kind, the steps it ran in. A step it did not run in cost it
    /// nothing, which the report pads back in.
    scripts: std::collections::HashMap<String, Vec<f32>>,
    /// Live nodes when the run ended.
    nodes: usize,
    /// Static colliders rebuilt because a script turned or resized their node.
    /// A move is a shift and costs nothing; a rebuild re-cooks the shape.
    collider_rebuilds: u32,
}

impl Timing {
    fn new(capacity: u32) -> Self {
        Timing {
            samples: Vec::with_capacity(capacity as usize),
            paused: 0,
            buckets: floptle_core::profile::Bucket::ALL
                .iter()
                .map(|_| Vec::with_capacity(capacity as usize))
                .collect(),
            scripts: std::collections::HashMap::new(),
            nodes: 0,
            collider_rebuilds: 0,
        }
    }

    /// Record one step. `advanced` is whether the session clock moved;
    /// `profile` is the frame in progress, read before it is folded.
    fn push(&mut self, ms: f32, advanced: bool, profile: &floptle_core::profile::FrameProfile) {
        if advanced {
            self.samples.push(ms);
            for (i, b) in floptle_core::profile::Bucket::ALL.iter().enumerate() {
                self.buckets[i].push(profile.frame_total(*b));
            }
            for (kind, ms) in profile.frame_scripts() {
                match self.scripts.get_mut(kind) {
                    Some(v) => v.push(ms),
                    None => {
                        self.scripts.insert(kind.to_owned(), vec![ms]);
                    }
                }
            }
        } else {
            self.paused += 1;
        }
    }

    /// Steps that took longer than the fixed tick they simulate. Every one of
    /// those, in a window, is the game falling behind real time.
    fn overloaded(&self) -> usize {
        let slice = DT * 1000.0;
        self.samples.iter().filter(|&&ms| ms > slice).count()
    }

    /// `(bucket name, p50, max)` for each bucket that cost anything, costliest
    /// p50 first.
    fn bucket_rows(&self) -> Vec<(&'static str, f32, f32)> {
        let mut rows: Vec<(&'static str, f32, f32)> = floptle_core::profile::Bucket::ALL
            .iter()
            .zip(&self.buckets)
            .filter_map(|(b, v)| {
                let mut v = v.clone();
                v.sort_by(f32::total_cmp);
                let max = pct(&v, 1.0);
                (max > 0.0).then(|| (b.name(), pct(&v, 0.5), max))
            })
            .collect();
        rows.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.2.total_cmp(&a.2)));
        rows
    }

    /// `(script kind, p50, max)` over every simulating step, costliest first.
    fn script_rows(&self) -> Vec<(String, f32, f32)> {
        let n = self.samples.len();
        let mut rows: Vec<(String, f32, f32)> = self
            .scripts
            .iter()
            .map(|(k, v)| {
                let mut v = v.clone();
                v.resize(n.max(v.len()), 0.0);
                v.sort_by(f32::total_cmp);
                (k.clone(), pct(&v, 0.5), pct(&v, 1.0))
            })
            .collect();
        rows.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.2.total_cmp(&a.2)).then(a.0.cmp(&b.0)));
        rows
    }

    /// The sorted samples. Sorting a copy, so `samples` keeps the order the
    /// steps ran in for anything that later wants to see a trend.
    fn sorted(&self) -> Vec<f32> {
        let mut v = self.samples.clone();
        // `total_cmp`, not `partial_cmp().unwrap()`: a NaN sample would panic
        // there, and a timing probe that takes the process down is worse than
        // one that reports a strange number.
        v.sort_by(f32::total_cmp);
        v
    }

    fn mean(&self) -> f32 {
        if self.samples.is_empty() {
            return 0.0;
        }
        self.samples.iter().sum::<f32>() / self.samples.len() as f32
    }
}

/// The `p`th percentile of an ascending slice, by nearest rank.
///
/// Nearest rank rather than interpolation: every value it can return is a
/// sample that actually happened, which is what makes "p95 was 6.4 ms" a
/// statement about a frame rather than about arithmetic. Empty is 0.0 — a run
/// with no steps has no p95, and there is nowhere here to say so; the caller
/// prints the sample count beside it.
fn pct(sorted: &[f32], p: f32) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    // ceil(p × n), clamped into the slice: p95 of 100 samples is the 95th, p95
    // of 3 samples is the 3rd, and p0 is the 1st rather than an index of -1.
    let rank = (p * sorted.len() as f32).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// A headless client of the session the project is hosting — `--ghosts N`.
///
/// **`floptle run` could already host a real session** — `net.host{}` with
/// neither `port` nor `relay` stands up the in-editor loopback harness with no
/// GPU and no window, and `net.role`, `synced`, `onRpc`, `net.rpc{to = peer}`,
/// `net.spawn` and `scene.load` all work under it. Nothing could join it. The
/// ghost client existed too (`Editor::net_join_local`), but it hung off the
/// Editor and was reachable only from the 🌐 panel's button, so everything that
/// is only true across the wire was untestable except by a person clicking in a
/// GUI or by two machines: a client's mirror, targeted RPCs reaching the peer
/// they named and only that peer, late joiners receiving current `synced`
/// values, and — the one that matters most — interest management, whose whole
/// promise is about what a client is not sent.
///
/// These are owned by the run loop rather than by the Editor: the
/// Editor holds exactly one ghost and one Lua VM, and N of either is a design
/// question this verb does not need to answer to make the wire observable.
struct Ghost {
    session: floptle_net::NetSession,
    /// Its own world, built from the same scene doc a remote client would load.
    world: floptle_core::World,
}

impl Ghost {
    /// What this client is actually **being sent** — the question interest
    /// management exists to answer, and the one nothing could ask before.
    ///
    /// Deliberately not `net_entities`, which counts the ids this client bound
    /// locally from the scene file and is therefore the same number whether the
    /// server replicates everything or nothing. See
    /// [`floptle_net::NetSession::nodes_receiving`].
    fn receiving(&self) -> usize {
        self.session.nodes_receiving()
    }
}

/// Join up to `want` ghosts once the project is hosting, then tick the ones
/// that are already in.
///
/// Joining is lazy because hosting is the project's decision, not this verb's:
/// the script calls `net.host{}` on whichever frame its lobby flow reaches, and
/// a ghost that tried to connect before that would find nothing and be counted
/// as a client that failed rather than one that had not been invited yet.
fn pump_ghosts(ed: &mut crate::Editor, ghosts: &mut Vec<Ghost>, want: usize) {
    if ghosts.len() < want
        && ed.net_server.is_some()
        && let (Some(hub), Some(doc)) = (ed.net_hub.as_ref(), ed.net_scene_doc.clone())
    {
        let mut world = floptle_core::World::default();
        floptle_scene::spawn_into(&doc, &mut world);
        // Impaired like any other link when `FLOPTLE_NET_IMPAIR` is set, so
        // "does this hold up under 50 ms and 2% loss" is a question this verb
        // can answer rather than one that needs two machines.
        let mut session = floptle_net::NetSession::client(
            crate::Editor::net_impair_wrap(Box::new(hub.connect())),
            ed.input_map_hash(),
        );
        session.register_scene(&world);
        ghosts.push(Ghost { session, world });
    }
    for g in ghosts.iter_mut() {
        g.session.tick_client(&mut g.world);
        // A ghost runs no scripts, so nothing would ever drain these and they
        // would grow for the whole run.
        let _ = g.session.take_rpcs();
        let _ = g.session.take_events();
        let _ = g.session.take_synced();
        let _ = g.session.take_anim_updates();
    }
    // Follow scene switches exactly as a remote client does: reload from disk
    // into the ghost's own world and rebind its NetIds. Without this a ghost
    // holds stale ids after `scene.load` and silently discards every snapshot,
    // which makes a working server look like a broken one.
    for (i, g) in ghosts.iter_mut().enumerate() {
        let Some(scene) = g.session.take_scene_switch() else { continue };
        let loaded = ed.resolve_scene_request(&scene).and_then(|p| floptle_scene::load(&p).ok());
        match loaded {
            Some(doc) => {
                g.world = floptle_core::World::default();
                floptle_scene::spawn_into(&doc, &mut g.world);
                g.session.rebind_scene(&mut g.world);
            }
            None => floptle_say::say_err!("ghost {i}: could not load \"{scene}\" — it is now out of the game"),
        }
    }
}

/// What the wire did, per client. The 🌐 panel knows all of this already; this
/// is the same numbers reaching a process with no window.
fn ghost_report(ghosts: &[Ghost]) -> Vec<serde_json::Value> {
    ghosts
        .iter()
        .enumerate()
        .map(|(i, g)| {
            let stats = g.session.stats(floptle_net::SERVER);
            serde_json::json!({
                "ghost": i,
                "connected": g.session.is_connected(),
                // The count a relevancy test reads. `net.setRelevant(node, peer,
                // false)` is verified by this number going down for that peer
                // and not for the others — which is the whole promise.
                // Nodes actually being sent state, not ids bound locally.
                "receiving": g.receiving(),
                "rtt_ms": stats.rtt_ms,
                "loss": stats.loss,
            })
        })
        .collect()
}

/// The verb's flags, as one value. Each is described on its command-line
/// flag in `cli.rs`; the short of it:
///
/// * `steam` (`--steam`) is the explicit opt-in that lets this verb talk to a
///   real Steam client (Spacewar 480 if the project sets no app id) — off by
///   default, so an ordinary run (CI included) never tries to reach one.
/// * `timing` (`--timing`) collects a real-milliseconds sample per step and
///   reports the distribution. It does not change what the run does or how far
///   it goes — see the module docs.
/// * `alloc` (`--alloc`) measures Lua-heap allocation per frame, in total and
///   per script, with the collector stopped across a mid-run window.
/// * `seed` (`--seed`) pins the game's randomness so two runs are the same run.
#[derive(Debug, Clone, Default)]
pub(crate) struct Options {
    /// `--script-budget-ms`: the scripts' watchdog for this run.
    pub(crate) script_budget_ms: Option<u64>,
    pub(crate) json: bool,
    pub(crate) steam: bool,
    pub(crate) timing: bool,
    pub(crate) alloc: bool,
    pub(crate) seed: Option<u32>,
    /// `--ghosts N`: how many headless clients to join the session the project
    /// hosts. Zero — the default — stands none up and costs nothing.
    pub(crate) ghosts: u32,
    /// `--join <addr>`: be a client of a server in another process, rather than
    /// hosting one.
    ///
    /// The other half of `--ghosts`, and the shape a dedicated-server project
    /// actually ships in: this is the real quic transport rather than the
    /// loopback hub, so it is the only way to test the wire itself. It also
    /// gets the ghosts' missing half for free — the run's own Lua is the
    /// client's, so `net.isServer()` answers false and the project's own
    /// scripts do the asserting.
    pub(crate) join: Option<String>,
    /// `--fps` / `--frame-jitter`: the display the frames are stepped for.
    pub(crate) pace: Pace,
}

/// Run `root` for `span`. Returns the process exit code.
pub(crate) fn run(root: &Path, scene: Option<&str>, span: Span, opts: Options) -> i32 {
    let Options { script_budget_ms, json, steam, timing, alloc, seed, ghosts: want_ghosts, join, pace } = opts;
    if !root.join("project.ron").is_file() {
        floptle_say::say_err!("{} is not a project directory (no project.ron)", root.display());
        return 2;
    }

    let mut ed = crate::Editor {
        // The game, as a player runs it: no editor tools from packages.
        game_packages_only: true,
        // Nothing draws, so gizmos and overlays would only cost work.
        show_gizmos: false,
        // The Console is the report. Mirroring to stderr as well would print
        // every line twice under --json, once as noise beside the document.
        console: ConsoleState { mirror_to_stderr: false, ..Default::default() },
        ..Default::default()
    };
    ed.open_project(root.to_path_buf());
    // `--seed`: pin `math.random` and the no-seed `rng()` form before the first
    // script runs, so two runs of a game that re-randomises its cast per run
    // are the same game — the only condition under which their `--timing` or
    // `--alloc` figures can be compared. The Lua state is built once per
    // editor and survives Play, so setting it here reaches the whole run.
    if let Some(seed) = seed {
        ed.script_host.set_seed(seed);
    }
    // Resolved from the project's own project.ron, not whatever `ed` cached
    // while opening — `open_project` doesn't hand the config back, and this
    // is a small file, cheap to read again.
    let cfg = floptle_scene::load_project(&root.join("project.ron"));
    if let Some(app_id) = crate::steam_boot::resolve_app_id(cfg.steam, steam)
        && let Some(platform) = crate::steam_boot::boot(app_id, false)
    {
        ed.script_host.set_platform(platform);
    }
    if let Some(s) = scene {
        let Some(path) = crate::inspect::resolve_scene(root, s) else {
            floptle_say::say_err!("no scene called {s} under {}", root.join("scenes").display());
            return 1;
        };
        ed.open_scene_file(&path.to_string_lossy());
    }

    // **Take the open phase out, do not count it.** Everything the open said —
    // a scene that arrived with bad wiring, a package that failed to load —
    // belongs in the report: it happened, and it happened before a script ran.
    // But pressing Play clears the Console (`toggle_play`, so a session shows
    // only its own output), which means remembering "the first N entries were
    // the open" both loses them and mislabels the first N of the run as though
    // they were them. Moving them somewhere Play cannot reach is exact.
    let opened: Vec<crate::console::ConsoleEntry> = std::mem::take(&mut ed.console.entries);

    ed.script_budget_override = script_budget_ms;
    ed.toggle_play();
    if !ed.playing {
        floptle_say::say_err!("the project did not enter play mode");
        return 1;
    }
    // Joining happens after Play starts, because that is the rule the session
    // itself enforces — and it is the project's own scripts that then run as a
    // client, which is what makes the client half assertable at all.
    if let Some(addr) = join.as_deref() {
        ed.net_join_quic(addr);
        if ed.net_play_client.is_none() {
            // **the reason is on the console, not in the script LOG.** This used
            // to drain the script host and then say "the reason is in the log
            // above" — but nothing a script wrote is what failed. `net_join_quic`
            // reports its refusals (a transport that would not connect, a peer
            // already in a session) by pushing a Console entry, which
            // `drain_script_logs` does not touch. So the one message a person
            // gets when a join fails was a pointer at an empty log.
            ed.drain_script_logs();
            for e in &ed.console.entries {
                floptle_say::say_err!("  {}", e.msg);
            }
            floptle_say::say_err!("could not join {addr} — is a `floptle serve` listening there?");
            return 1;
        }
    }
    let asked = span.steps(pace.fps);
    // What the loop stepped, frame by frame: with --frame-jitter no two
    // frames are the same length.
    let mut stepped = 0.0f32;
    // Counted, not assumed. The number asked for is an echo of the command
    // line rather than an observation, and the loop can end early, so the two
    // are not the same number. A field a caller reads to know how far the run
    // got has to have been measured by the thing that got there.
    let mut steps = 0u32;
    // **The clock, not the step count.** A step is not a promise that anything
    // moved: a paused session — which is what the Play-start terrain hold makes
    // one until the ground exists — steps happily with `dt = 0`. Reporting
    // `steps × DT` therefore published a span the run had not simulated, and it
    // was the confident kind of wrong: 3600 steps, "60.00s of simulated time",
    // and a world where `time` never left zero. `play_t` is the
    // clock the scripts themselves read, so it cannot disagree with them.
    let t0 = ed.play_t;
    // Allocated up front, before the first step, so the loop never grows a Vec
    // inside the region it is timing.
    let mut clock = timing.then(|| Timing::new(asked));
    // The breakdown under the step cost comes from the profiler, which is off
    // until something asks. Turned on before the first step so the first
    // step's buckets are there too.
    if timing {
        ed.script_host.profile().borrow_mut().enable(true);
    }
    // `--alloc`: how much Lua heap a frame makes. Measured across a window in
    // the middle of the run — after the opening frames, which allocate the
    // world rather than a steady frame — with the collector stopped, because
    // it cannot be measured with the collector running (see
    // `ScriptHost::gc_stop`).
    let window = alloc.then(|| AllocWindow::plan(asked)).flatten();
    if alloc && window.is_none() {
        floptle_say::say_err!(
            "--alloc needs at least {} steps to measure a settled frame; this run is {asked}, \
             so no allocation figure is reported",
            AllocWindow::MIN_SPAN
        );
    }
    let mut ghosts: Vec<Ghost> = Vec::new();
    let mut allocated: Option<f64> = None;
    // …and which scripts made it: bytes per frame per script kind, from the
    // same window, sampled around each hook call while the collector is off.
    let mut by_script: Vec<(String, f64)> = Vec::new();
    // **A client runs in real time.** A regression run steps as fast as the
    // CPU allows, which is right for a run that answers only to itself; a run
    // that has joined a server is a peer of something ticking on the wall
    // clock, and stepping ahead of it is an input clock racing the server's
    // until the server drops the peer. So with `--join` each step waits for its
    // tick period, the way the dedicated server paces its own loop: sleep to
    // the next tick, and give up lost time rather than sprint to catch up.
    let mut pacer = Pacer::new(join.is_some().then(|| std::time::Duration::from_secs_f32(DT)));
    // Real time given to background terrain generation and streaming, which
    // runs on the wall clock while this loop runs on the step count.
    let terrain_deadline = floptle_core::time::Instant::now() + TERRAIN_BUDGET;
    let mut terrain_held = std::time::Duration::ZERO;
    for step in 0..asked {
        pacer.wait();
        // Before the step's clock starts, so the frame timing is the game's.
        terrain_held += ed.wait_for_terrain_workers(terrain_deadline);
        if let Some(w) = &window {
            if step == w.start {
                ed.script_host.gc_collect();
                ed.script_host.gc_stop();
                ed.script_host.track_alloc(true);
            } else if step == w.end {
                let grew = ed
                    .script_host
                    .lua_used_memory()
                    .saturating_sub(w.at.get());
                let frames = w.frames() as f64;
                allocated = Some(grew as f64 / frames);
                by_script = ed
                    .script_host
                    .alloc_by_script()
                    .into_iter()
                    .map(|(kind, bytes)| (kind, bytes as f64 / frames))
                    .collect();
                ed.script_host.track_alloc(false);
                ed.script_host.gc_restart();
                ed.script_host.gc_collect();
            }
            // Sampled after the collect+stop above, on the same step.
            if step == w.start {
                w.at.set(ed.script_host.lua_used_memory());
            }
        }
        // The clock before the step, so the step can be asked afterwards whether
        // it was a frame of the game or a frame of the loading hold.
        let was = ed.play_t;
        let began = floptle_core::time::Instant::now();
        // The streaming half of a frame, which this loop is otherwise missing.
        // Without it the Play-start terrain hold never lifts, and a held session
        // is a paused one: no fixed tick, so no rails, no physics, and a `dt` of
        // zero handed to every script. The run still counted its steps and still
        // reported its full span of simulated time — it had simply simulated
        // none of it, which is the one failure a verb built to be believed must
        // not have. See `pump_world_streaming`.
        ed.pump_world_streaming();
        let dt = pace.dt(step);
        stepped += dt;
        ed.tick_headless_ui_clock(dt);
        // The frame's input, opened the way the windowed frame opens it:
        // last frame's edges forgotten before anything resolves. Without it a
        // simulated press stayed a press, and `input.justPressed` answered
        // true on every frame after the first. No gamepads: see
        // `begin_input_frame`.
        ed.begin_input_frame(false);
        ed.play_step(dt, true);
        // After the step, so a ghost sees the tick the server has just
        // finished rather than the one before it.
        if want_ghosts > 0 {
            pump_ghosts(&mut ed, &mut ghosts, want_ghosts as usize);
        }
        // **The engine's frame, and nothing after it.** Everything below —
        // draining the log, folding the profiler — is this file's bookkeeping,
        // and charging the game for it would make the number depend on how
        // chatty the project's `print`s are.
        if let Some(c) = clock.as_mut() {
            let ms = began.elapsed().as_secs_f32() * 1000.0;
            c.push(ms, ed.play_t > was, &ed.script_host.profile().borrow());
        }
        steps += 1;
        // …and closed the way the windowed frame closes it: the per-frame key,
        // button, wheel and text edges cleared, so `input.pressed` and
        // `input.clicked` are true for one frame and not for the rest of the
        // run. Outside the timed region because it also drains the script log,
        // which is this file's bookkeeping rather than the game's frame.
        //
        // That drain is the editor's, done per frame rather than at the end for
        // the same reason the editor does it: the host holds every line until
        // somebody asks, and a long run of a script that logs each step would
        // otherwise grow that buffer without limit. The Console it drains into
        // merges consecutive repeats into a count and caps its history, so
        // draining early is what keeps a ten-thousand-step run cheap.
        //
        // It is not what makes the log arrive — the drain after Stop below would
        // collect it all anyway. What was missing before was any drain at all,
        // which is why a run of a project raising on every step reported
        // "nothing raised".
        ed.finish_input_frame();
        // Fold this step into the profiler's history, the way `Editor::render`
        // folds one windowed frame. Without this, `perf.ms`
        // and friends read every bucket as "no frame has completed yet" for
        // the whole run — enabled, and silently wrong in the same shape the
        // whole `perf` API exists to refuse: a value that reads as zero and
        // means "never measured". `record`/`record_script` already run during
        // `play_step` (scripts, physics), so this is the one missing piece,
        // not new instrumentation. Counts that come from a GPU gather (draws,
        // instances, lights…) stay at their true value here: `run` has no
        // renderer at all, so zero is what they honestly are, not a bug.
        ed.end_profile_frame();
        // A script that asked to quit has said the run is over, and stepping a
        // stopped session further would report on a world nobody is in.
        if !ed.playing {
            break;
        }
    }
    // Stop the way the editor stops, so teardown runs and anything it reports
    // (a queue that outlived its session, a host that failed to reset) is in
    // the report rather than lost with the process.
    if ed.playing {
        ed.toggle_play();
    }
    // …and once more, for anything the teardown itself said.
    ed.drain_script_logs();

    let simulated = (ed.play_t - t0).max(0.0);
    let terrain = TerrainHold { held: terrain_held, still_busy: ed.terrain_worker_busy() };
    if let Some(c) = clock.as_mut() {
        c.nodes = ed.world.len();
        c.collider_rebuilds = ed.static_rebuilds;
    }
    report(
        &opened,
        &ed.console,
        steps,
        asked,
        simulated,
        Measured { clock: clock.as_ref(), allocated, by_script: &by_script, seed, ghosts: &ghosts, terrain, stepped, fps: pace.fps },
        json,
    )
}

/// The one line a run ends with.
///
/// Its own function because it is the sentence a caller believes without
/// checking anything else, and it has to be readable by a test that asserts
/// what it says. `simulated` is measured off the session clock; `steps × DT` is
/// only what the loop was asked to step.
fn summary_line(steps: u32, asked: u32, simulated: f32, stepped: f32, errors: usize, warnings: usize) -> String {
    let mut ran = format!("ran {steps} step(s), {simulated:.2}s of simulated time");
    if steps < asked {
        // The session ended before the span did. Said out loud, because a run
        // that stopped early and a run that finished report the same way
        // otherwise, and only one of them answered the question that was asked.
        ran.push_str(&format!(" — the session ended after {steps} of {asked}"));
    }
    // Stepped but not simulated: the session was paused for some of it. Named
    // rather than smoothed over, because a run that advanced nothing looks
    // exactly like a game whose world was never built, and whoever is reading
    // this is about to go looking for the wrong thing.
    if stepped - simulated > 1e-3 {
        ran.push_str(&format!(
            " — PAUSED for {:.2}s of that, which was stepped but not simulated",
            stepped - simulated
        ));
    }
    match (errors, warnings) {
        (0, 0) => format!("{ran} — nothing raised"),
        (0, w) => format!("{ran} — {w} warning(s)"),
        (e, 0) => format!("{ran} — {e} error(s)"),
        (e, w) => format!("{ran} — {e} error(s), {w} warning(s)"),
    }
}

/// The line `--ghosts` adds.
///
/// Its own function for the reason `summary_line` is one: a caller believes it
/// without checking anything else, so a test has to be able to read it.
///
/// **A ghost that never connected is said out loud.** A run that stood up two
/// clients and joined neither otherwise looks exactly like a run where both
/// joined and were sent nothing, and those are opposite problems.
fn ghosts_line(ghosts: &[Ghost]) -> String {
    let joined = ghosts.iter().filter(|g| g.session.is_connected()).count();
    if joined == 0 {
        return format!(
            "{} ghost client(s) stood up and NONE connected — the project never hosted, or \
             hosted somewhere a loopback client cannot reach (net.host{{}} with no port and \
             no relay is the in-process harness)",
            ghosts.len()
        );
    }
    let seen: Vec<String> = ghosts.iter().map(|g| g.receiving().to_string()).collect();
    format!(
        "{joined} of {} ghost client(s) connected — each is sent [{}] replicated node(s). A \
         number that differs between clients is interest management doing its job; one that \
         is zero everywhere is a session nothing was replicated into",
        ghosts.len(),
        seen.join(", ")
    )
}

/// Holds a loop to one step per `period` of wall time — the dedicated server's
/// own pacing, for a run that has joined one. `None` paces nothing, which is the
/// regression run: as fast as the CPU allows.
struct Pacer {
    period: Option<std::time::Duration>,
    next: std::time::Instant,
}

impl Pacer {
    fn new(period: Option<std::time::Duration>) -> Self {
        Self { period, next: std::time::Instant::now() + period.unwrap_or_default() }
    }

    /// Wait for the next tick. Behind schedule, the lost time is given up rather
    /// than sprinted after, which would run the world faster than real time and
    /// make the server's picture of this client wrong all at once.
    fn wait(&mut self) {
        let Some(period) = self.period else { return };
        let now = std::time::Instant::now();
        if self.next > now {
            std::thread::sleep(self.next - now);
            self.next += period;
        } else {
            self.next = now + period;
        }
    }
}

/// The lines under the `--timing` total: whether the game kept up, what the
/// step was made of, and which scripts cost the most.
fn breakdown_lines(c: &Timing) -> Vec<String> {
    let mut out = Vec::new();
    if c.samples.is_empty() {
        return out;
    }
    let over = c.overloaded();
    if over > 0 {
        out.push(format!(
            "  overloaded: {over} of {} step(s) cost more than the {:.1} ms tick slice — on this \
             machine the game falls behind real time there",
            c.samples.len(),
            DT * 1000.0
        ));
    }
    let buckets = c.bucket_rows();
    if !buckets.is_empty() {
        let row: Vec<String> =
            buckets.iter().map(|(b, p50, max)| format!("{b} {p50:.2}/{max:.2}")).collect();
        out.push(format!("  by bucket, p50/max ms: {}", row.join(" · ")));
    }
    let scripts = c.script_rows();
    if !scripts.is_empty() {
        const TOP: usize = 8;
        let mut row: Vec<String> = scripts
            .iter()
            .take(TOP)
            .map(|(k, p50, max)| format!("{k} {p50:.2}/{max:.2}"))
            .collect();
        if scripts.len() > TOP {
            row.push(format!("+{} more", scripts.len() - TOP));
        }
        out.push(format!("  by script, p50/max ms: {}", row.join(" · ")));
    }
    out.push(format!("  nodes: {}", c.nodes));
    if c.collider_rebuilds > 0 {
        out.push(format!(
            "  static colliders rebuilt: {} (a script turned or resized a Collidable node; a move \
             costs nothing, a turn or resize re-cooks the shape)",
            c.collider_rebuilds
        ));
    }
    out
}

/// The line `--timing` adds.
///
/// Its own function for the same reason `summary_line` is one: it is a sentence
/// a reader believes without checking anything else, so a test has to be able
/// to read it.
fn timing_line(c: &Timing) -> String {
    let sorted = c.sorted();
    // Nothing simulated. Saying so is the whole answer — printing four zeros
    // would be a frame cost of nothing, which is the "reads as zero, means
    // never measured" shape this file already refuses elsewhere.
    if sorted.is_empty() {
        return format!(
            "step cost: nothing to time — all {} step(s) were stepped without advancing the clock",
            c.paused
        );
    }
    let mut line = format!(
        "step cost over {} simulating step(s): p50 {:.2} ms, p95 {:.2} ms, p99 {:.2} ms, \
         max {:.2} ms (mean {:.2} ms)",
        sorted.len(),
        pct(&sorted, 0.50),
        pct(&sorted, 0.95),
        pct(&sorted, 0.99),
        pct(&sorted, 1.0),
        c.mean(),
    );
    if c.paused > 0 {
        line.push_str(&format!(
            " — {} paused step(s) not counted, which is the loading hold and not a frame",
            c.paused
        ));
    }
    line
}

fn level_str(l: floptle_script::LogLevel) -> &'static str {
    match l {
        floptle_script::LogLevel::Error => "error",
        floptle_script::LogLevel::Warn => "warning",
        floptle_script::LogLevel::Debug => "print",
    }
}

/// Print what happened. Returns the exit code: 1 if anything raised, in either
/// phase — a scene that could not be wired is as much a failure as a script
/// that threw, and a caller checking one exit code has to hear about both.
/// What a run measured, as opposed to what it did — each half present only
/// when it was asked for, so "not measured" and "measured as zero" stay
/// different things all the way to the report.
struct Measured<'a> {
    clock: Option<&'a Timing>,
    /// Bytes of Lua heap a frame allocates (`--alloc`).
    allocated: Option<f64>,
    /// …and how much of that each script kind allocated inside its hook calls,
    /// bytes per frame, largest first. Empty when `--alloc` was not asked for
    /// or nothing was attributed.
    by_script: &'a [(String, f64)],
    /// `--seed`, when given — echoed so a report says which run it describes.
    seed: Option<u32>,
    /// The headless clients `--ghosts` stood up, and what each was sent.
    /// Empty when none were asked for — the report then says nothing about
    /// clients at all, rather than reporting zero of them.
    ghosts: &'a [Ghost],
    terrain: TerrainHold,
    /// Seconds the loop stepped, frame by frame.
    stepped: f32,
    /// The frame rate it stepped at.
    fps: f32,
}

/// Real time the run gives background terrain threads, in total. `shot
/// --after` gives the same, or a game that streams new terrain after a scene
/// load mid-play holds for it under `run` and photographs its loading screen
/// under `shot`.
pub(crate) const TERRAIN_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);

/// How the run waited on background terrain generation and streaming.
#[derive(Clone, Copy, Default)]
struct TerrainHold {
    /// Real time spent holding the step for it.
    held: std::time::Duration,
    /// Generation or streaming was still running when the run ended: the world
    /// the run tested was not the finished one.
    still_busy: bool,
}

impl TerrainHold {
    /// The report line, or none when the run never waited and nothing is left.
    fn line(&self) -> Option<String> {
        let held = self.held.as_secs_f32();
        match (self.still_busy, held >= 0.05) {
            (true, _) => Some(format!(
                "background terrain generation was still running when the run ended ({held:.1}s of real \
                 time given to it); the world this run tested was not finished"
            )),
            (false, true) => Some(format!("held {held:.1}s of real time for background terrain generation")),
            (false, false) => None,
        }
    }
}

/// How many scripts the text report names under `--alloc`. The JSON carries
/// them all; a person wants the ones that matter and a count of the rest.
const ALLOC_LINES: usize = 8;

fn report(
    opened: &[crate::console::ConsoleEntry],
    console: &ConsoleState,
    steps: u32,
    asked: u32,
    simulated: f32,
    measured: Measured<'_>,
    json: bool,
) -> i32 {
    let Measured { clock, allocated, by_script, seed, ghosts, terrain, stepped, fps } = measured;
    use floptle_script::LogLevel;
    let all = || opened.iter().map(|e| ("open", e)).chain(console.entries.iter().map(|e| ("play", e)));
    let errors = all().filter(|(_, e)| e.level == LogLevel::Error).count();
    let warnings = all().filter(|(_, e)| e.level == LogLevel::Warn).count();

    if json {
        let lines: Vec<serde_json::Value> = all()
            .map(|(phase, e)| {
                let mut o = serde_json::json!({
                    "level": level_str(e.level),
                    "message": e.msg,
                    // Repeats are merged at ingest, so a per-frame line is one
                    // entry with a count rather than a flood.
                    "count": e.count,
                    // Which side of Play it happened on. A scene that arrived
                    // broken and a script that raised on frame 40 are different
                    // problems and a caller should not have to guess.
                    "phase": phase,
                });
                if let Some((file, line)) = &e.source {
                    o["source"] = serde_json::json!({ "file": file, "line": line });
                }
                o
            })
            .collect();
        let mut doc = serde_json::json!({
            "ok": errors == 0,
            // What actually ran, and what was asked for. They differ when the
            // session ended early, and a caller reading only the first number
            // would think it got the run it requested.
            "steps": steps,
            "requested": asked,
            // Measured off the session clock, not `steps × DT`: a paused
            // session steps without advancing, and this field is what a caller
            // reads to know whether anything happened.
            "seconds": simulated,
            // What the loop stepped. The two differ exactly when the session
            // was paused for some of the run, and a caller comparing them can
            // see that without parsing a sentence.
            "stepped": stepped,
            // The frame rate the run stepped at (`--fps`); ticks keep their own.
            "fps": fps,
            "errors": errors,
            "warnings": warnings,
            "log": lines,
            // Real seconds the steps waited on background terrain work, and
            // whether it was still running at the end.
            "terrain_held_s": terrain.held.as_secs_f32(),
            "terrain_still_generating": terrain.still_busy,
        });
        // Absent unless ghosts were asked for, by the same rule: an empty
        // `clients: []` on a run that stood none up reads as "nobody could
        // join", which is a claim about the netcode rather than about the
        // command line.
        if !ghosts.is_empty() {
            doc["clients"] = serde_json::Value::Array(ghost_report(ghosts));
        }
        // **What the session actually put on the wire, by message kind**.
        //
        // ⚠ Absent on a run with no session rather than an empty list: "this
        // game sends nothing" and "nothing was measured" are opposite facts,
        // and a capacity figure derived from the second would be a guess
        // wearing a measurement's clothes.
        //
        // A real match measured 487 bytes per player per frame — far too much
        // for a rollback game, which should be sending inputs. This is the
        // reading that says which kind of message is spending it, without a
        // human at the editor.
        let traffic = floptle_net::traffic_since_last_read(true);
        if !traffic.is_empty() {
            doc["traffic"] = serde_json::json!(
                traffic
                    .iter()
                    .map(|(kind, count, bytes)| {
                        serde_json::json!({"kind": kind, "count": count, "bytes": bytes})
                    })
                    .collect::<Vec<_>>()
            );
        }
        // Present only under `--timing`, and absent rather than zeroed when it
        // was not asked for: a reader who finds `p95_ms: 0` in a document has
        // been told a frame took no time, which is the "reads as zero, means
        // never measured" shape the whole `perf` API exists to refuse.
        if let Some(c) = clock {
            let sorted = c.sorted();
            doc["timing"] = serde_json::json!({
                // How many steps this distribution is of — the simulating ones.
                // `steps` above is every step the loop took, and the two differ
                // by exactly `paused`, so a caller can see the split without
                // parsing a sentence.
                "samples": sorted.len(),
                "paused": c.paused,
                "mean_ms": c.mean(),
                "p50_ms": pct(&sorted, 0.50),
                "p95_ms": pct(&sorted, 0.95),
                "p99_ms": pct(&sorted, 0.99),
                "max_ms": pct(&sorted, 1.0),
                // Steps that cost more than the tick they simulate: the game
                // was running slower than real time on this machine.
                "overloaded": c.overloaded(),
                "tick_ms": DT * 1000.0,
                "nodes": c.nodes,
                "collider_rebuilds": c.collider_rebuilds,
                "buckets": c.bucket_rows().iter().map(|(b, p50, max)| {
                    serde_json::json!({"bucket": b, "p50_ms": p50, "max_ms": max})
                }).collect::<Vec<_>>(),
                "scripts": c.script_rows().iter().map(|(k, p50, max)| {
                    serde_json::json!({"script": k, "p50_ms": p50, "max_ms": max})
                }).collect::<Vec<_>>(),
            });
        }
        // Absent, not zero, when it was not asked for — the rule the timing
        // block follows: a `bytes_per_frame: 0` reads as "allocates nothing",
        // which is a claim, and the wrong one.
        if let Some(a) = allocated {
            let attributed: f64 = by_script.iter().map(|(_, b)| b).sum();
            doc["alloc"] = serde_json::json!({
                "bytes_per_frame": a,
                "kb_per_frame": a / 1024.0,
                // Per script kind, largest first — what the total is made of.
                // What no hook call accounts for (the scene mirror, UI, the
                // host's own bookkeeping) is the difference, given as a number
                // rather than left to be worked out.
                "by_script": by_script
                    .iter()
                    .map(|(kind, b)| serde_json::json!({
                        "script": kind,
                        "bytes_per_frame": b,
                        "kb_per_frame": b / 1024.0,
                    }))
                    .collect::<Vec<_>>(),
                "unattributed_bytes_per_frame": (a - attributed).max(0.0),
            });
        }
        // Present only when a seed was given: absent means "this run drew its
        // randomness from the clock", which a comparison must know.
        if let Some(seed) = seed {
            doc["seed"] = serde_json::json!(seed);
        }
        floptle_say::say!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
        return i32::from(errors > 0);
    }

    // The same collapsing `check` does, for the same reason and through the same
    // function. Opening a real project reports one hidden panel once per child:
    // fifty-two lines saying one thing, in front of the one line that matters.
    // The Console already merges repeats that are adjacent (`ConsoleState::push`);
    // this catches the ones separated by other output.
    let mut groups: Vec<(&str, String, &crate::console::ConsoleEntry, u32)> = Vec::new();
    for (phase, e) in all() {
        let key = crate::console::repeat_shape(&e.msg);
        match groups.iter_mut().find(|(p, k, f, _)| *p == phase && *k == key && f.level == e.level) {
            Some(g) => g.3 += e.count,
            None => groups.push((phase, key, e, e.count)),
        }
    }
    for (phase, _, e, count) in &groups {
        let repeat = if *count > 1 { format!(" (x{count})") } else { String::new() };
        match &e.source {
            Some((file, line)) => {
                floptle_say::say!("{}: {phase}: {file}:{line}: {}{repeat}", level_str(e.level), e.msg)
            }
            None => floptle_say::say!("{}: {phase}: {}{repeat}", level_str(e.level), e.msg),
        }
    }
    floptle_say::say!("{}", summary_line(steps, asked, simulated, stepped, errors, warnings));
    if let Some(line) = terrain.line() {
        floptle_say::say!("{line}");
    }
    if !ghosts.is_empty() {
        floptle_say::say!("{}", ghosts_line(ghosts));
    }
    if let Some(c) = clock {
        floptle_say::say!("{}", timing_line(c));
        for line in breakdown_lines(c) {
            floptle_say::say!("{line}");
        }
    }
    if let Some(a) = allocated {
        floptle_say::say!(
            "scripts allocate {:.1} KB per frame of Lua heap — measured with the collector \
             stopped, which is the only way it CAN be measured (with it running, a collection \
             inside the window eats part of what the window allocated)",
            a / 1024.0
        );
        for line in alloc_lines(a, by_script) {
            floptle_say::say!("{line}");
        }
    }
    if let Some(seed) = seed {
        floptle_say::say!("seeded with {seed}: math.random and rng() are pinned, so this run repeats");
    }
    i32::from(errors > 0)
}

/// The per-script lines under the `--alloc` total: the largest few, a count of
/// the rest, and what no script hook accounts for.
///
/// Its own function so a test can read what it says. Names are script kinds —
/// what the author calls them — and the figures are per frame like the total,
/// so the column can be read against it directly.
fn alloc_lines(total: f64, by_script: &[(String, f64)]) -> Vec<String> {
    let mut out = Vec::new();
    if by_script.is_empty() {
        return out;
    }
    let width = by_script.iter().take(ALLOC_LINES).map(|(k, _)| k.len()).max().unwrap_or(0);
    let width = width.max("(outside any script hook)".len());
    for (kind, b) in by_script.iter().take(ALLOC_LINES) {
        out.push(format!("  {kind:<width$}  {:>7.1} KB/frame", b / 1024.0));
    }
    if by_script.len() > ALLOC_LINES {
        let rest: f64 = by_script.iter().skip(ALLOC_LINES).map(|(_, b)| b).sum();
        out.push(format!(
            "  {:<width$}  {:>7.1} KB/frame",
            format!("({} more scripts)", by_script.len() - ALLOC_LINES),
            rest / 1024.0
        ));
    }
    let attributed: f64 = by_script.iter().map(|(_, b)| b).sum();
    let outside = (total - attributed).max(0.0);
    out.push(format!("  {:<width$}  {:>7.1} KB/frame", "(outside any script hook)", outside / 1024.0));
    out.push(
        "  per-script figures are sampled around each hook call; the heap counter moves in \
         16 KB pages, so read them over the whole window rather than frame by frame"
            .to_string(),
    );
    out
}

#[cfg(test)]
mod alloc_window_tests {
    use super::AllocWindow;

    /// **The per-script lines add up to the total.** The largest few are named,
    /// the rest are counted, and what no hook accounts for is a number — so a
    /// reader can see where a total that a vector change barely moved is coming
    /// from, without doing the subtraction.
    #[test]
    fn the_alloc_lines_name_the_largest_and_account_for_the_rest() {
        let by: Vec<(String, f64)> = (0..10)
            .map(|i| (format!("script{i}"), (10 - i) as f64 * 1024.0))
            .collect();
        // 55 KB across the scripts, 5 KB outside any hook.
        let lines = super::alloc_lines(60.0 * 1024.0, &by);
        assert!(lines[0].starts_with("  script0"), "{lines:?}");
        assert!(lines[0].contains("10.0 KB/frame"), "{lines:?}");
        assert_eq!(lines.len(), super::ALLOC_LINES + 3, "{lines:?}");
        let more = &lines[super::ALLOC_LINES];
        assert!(more.contains("(2 more scripts)") && more.contains("3.0 KB/frame"), "{more}");
        let outside = &lines[super::ALLOC_LINES + 1];
        assert!(outside.contains("outside any script hook") && outside.contains("5.0 KB/frame"), "{outside}");
        assert!(super::alloc_lines(1.0, &[]).is_empty(), "nothing attributed prints no lines");
    }

    /// **The window sits inside the run, after the opening frames, and spans
    /// more than nothing.** Off by one at either end and the measurement
    /// either never closes — reporting nothing, silently — or describes the
    /// frames that build the world rather than the frames that play it.
    #[test]
    fn the_window_is_inside_the_run_and_never_empty() {
        for asked in AllocWindow::MIN_SPAN..4000 {
            let w = AllocWindow::plan(asked).expect("a long enough run plans a window");
            assert!(w.start >= 1, "{asked}: window starts at {} — no warm-up", w.start);
            assert!(w.end > w.start, "{asked}: window is empty ({}..{})", w.start, w.end);
            assert!(w.end < asked, "{asked}: window closes at {}, past the last step", w.end);
            assert!(w.frames() >= 1);
        }
    }

    /// A run too short to measure says so rather than reporting a number about
    /// the frames that were still opening the project.
    #[test]
    fn too_short_a_run_refuses_rather_than_guessing() {
        for asked in 0..AllocWindow::MIN_SPAN {
            assert!(AllocWindow::plan(asked).is_none(), "{asked} steps should refuse");
        }
        assert!(AllocWindow::plan(AllocWindow::MIN_SPAN).is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **A rebuild every frame is said, once — and a retag is not one.** A
    /// game that retags a node each frame patches the scripts' copy of the
    /// scene and is told nothing, the same as one that only moves things.
    /// What still rebuilds from scratch every frame (here, fed straight to
    /// the profiler) is named after half a second, once.
    #[test]
    fn rebuilding_the_mirror_every_frame_is_said_once_with_its_cause() {
        let d = std::env::temp_dir().join(format!("flrun-churn-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("scenes")).unwrap();
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::write(d.join("project.ron"), "(title: Some(\"t\"), entry_scene: Some(\"scenes/first.ron\"))").unwrap();
        std::fs::write(
            d.join("scripts/churn.lua"),
            "local n = 0\nfunction update(node, dt)\n  n = n + 1\n  node.tags = { 'wave' .. n }\nend\n",
        )
        .unwrap();
        std::fs::write(d.join("scripts/mover.lua"), "function update(node, dt)\n  node.x = node.x + dt\nend\n").unwrap();
        let said = |kind: &str, rebuild_each_frame: bool| {
            std::fs::write(
                d.join("scenes/first.ron"),
                format!("(name: \"s\", nodes: [(name: \"A\", scripts: [(kind: \"{kind}\")]), (name: \"B\")])"),
            )
            .unwrap();
            let mut ed = crate::Editor::default();
            ed.open_project(d.clone());
            ed.open_scene_file(&d.join("scenes/first.ron").to_string_lossy());
            ed.toggle_play();
            assert!(ed.playing);
            for _ in 0..90 {
                ed.pump_world_streaming();
                ed.play_step(DT, true);
                ed.drain_script_logs();
                if rebuild_each_frame {
                    ed.script_host.profile().borrow_mut().record_mirror(Some("the scene was replaced".into()), 0);
                }
                ed.end_profile_frame();
            }
            ed.console.entries.iter().filter(|e| e.msg.contains("rebuilt from scratch")).map(|e| e.msg.clone()).collect::<Vec<_>>()
        };
        assert!(said("churn", false).is_empty(), "a retag every frame is not a rebuild");
        assert!(said("mover", false).is_empty(), "moving a node is not a rebuild");
        let churn = said("mover", true);
        assert_eq!(churn.len(), 1, "said once per Play: {churn:?}");
        assert!(churn[0].contains("the scene was replaced"), "and names the cause: {churn:?}");
        assert!(!churn[0].contains("  "), "no hole where a line continuation was lost: {churn:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// **No loader echoes the contents of a file it was pointed at.** A scene
    /// or a script can name any path the engine then opens; if a loader's
    /// error quoted what it read, "point a texture at a file and read the
    /// Console" would be a way to read that file. So: files whose only line is
    /// a canary, named as a model, a texture, a tileset, a sky texture, an
    /// audio clip, a scene, a shader, a shader texture and a script — from
    /// inside the project (the loaders open them) and from outside it (the
    /// containment rule refuses them) — and afterwards no Console line, no
    /// script error and no loader's own error text carries the canary.
    ///
    /// The model and texture loaders need a GPU to be reached through the
    /// editor, so those two are asked directly as well.
    #[test]
    fn no_loader_quotes_the_contents_of_a_file_it_was_pointed_at() {
        const CANARY: &str = "CANARY-7f3a9";
        let d = std::env::temp_dir().join(format!(
            "flrun-canary-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        let root = d.join("proj");
        for sub in ["scenes", "scripts", "shaders", "audio", "models", "textures", "tiles"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        let body = format!("{CANARY}\n");
        let inside = [
            "models/canary.glb",
            "textures/canary.png",
            "tiles/canary.tileset.ron",
            "audio/canary.wav",
            "scenes/canary.ron",
            "shaders/canary.flsl",
            "scripts/canary.lua",
        ];
        for rel in inside {
            std::fs::write(root.join(rel), &body).unwrap();
        }
        std::fs::write(d.join("canary.txt"), &body).unwrap();
        let outside = d.join("canary.txt").to_string_lossy().to_string();
        std::fs::write(
            root.join("project.ron"),
            "(title: Some(\"t\"), entry_scene: Some(\"scenes/first.ron\"))",
        )
        .unwrap();
        // Inside refs by the extension each loader expects; outside refs are
        // the one file, which the containment rule turns away before any
        // loader sees it.
        let refs: [[&str; 7]; 2] = [
            inside,
            [&outside, &outside, &outside, &outside, &outside, &outside, &outside],
        ];
        let mut scene = String::from("(name: \"s\", nodes: [");
        for (i, [model, tex, tiles, clip, sc, shader, script]) in refs.iter().enumerate() {
            let script_kind = if i == 0 { "canary".to_string() } else { script.to_string() };
            scene.push_str(&format!(
                "(name: \"Mesh{i}\", matter: Mesh(asset_path: {model:?}), material: Some((texture: Some({tex:?}))), \
                   scripts: [(kind: \"prober{i}\")]), \
                 (name: \"Tiles{i}\", matter: Tilemap(cols: 1, rows: 1, tileset: {tiles:?})), \
                 (name: \"Sky{i}\", matter: Skybox(texture: Some({tex:?}))), \
                 (name: \"Post{i}\", matter: PostProcess(screen_shaders: [(shader: {shader:?})])), \
                 (name: \"Bad{i}\", scripts: [(kind: {script_kind:?})]), "
            ));
            std::fs::write(
                root.join(format!("scripts/prober{i}.lua")),
                format!(
                    "function start(node)\n\
                     \x20 node.model = {model:?}\n\
                     \x20 node:setShaderTexture('ramp', {tex:?})\n\
                     \x20 audio.play({clip:?})\n\
                     \x20 scene.load({sc:?})\n\
                     end\n"
                ),
            )
            .unwrap();
        }
        scene.push_str("])");
        std::fs::write(root.join("scenes/first.ron"), scene).unwrap();

        let mut ed = crate::Editor {
            console: ConsoleState { mirror_to_stderr: false, ..Default::default() },
            ..Default::default()
        };
        ed.open_project(root.clone());
        ed.toggle_play();
        assert!(ed.playing, "the fixture must enter play mode");
        for _ in 0..30 {
            ed.pump_world_streaming();
            ed.play_step(DT, true);
        }
        ed.drain_script_logs();
        let console: Vec<&str> = ed.console.entries.iter().map(|e| e.msg.as_str()).collect();
        let errors = ed.script_host.errors().join("\n");
        // The fixture did what it claims: the outside refs were refused and
        // the inside script was opened and failed to compile.
        assert!(
            console.iter().any(|m| m.contains("outside the project")),
            "the outside reference was never refused — did the loaders run?\n{console:#?}"
        );
        assert!(
            console.iter().any(|m| m.contains("canary") && !m.contains("not found") && !m.contains("outside")),
            "the inside script was never compiled:\n{console:#?}"
        );
        assert!(!errors.contains(CANARY), "a script error quoted the file:\n{errors}");
        for line in &console {
            assert!(!line.contains(CANARY), "a Console line quoted the file: {line}");
        }

        // The loaders a headless editor cannot reach, asked directly, plus
        // the ones it can — each formats its own error, and none may quote.
        let said = [
            floptle_assets::import(&root.join("models/canary.glb")).err().map(|e| e.to_string()),
            floptle_assets::import_rigged(&root.join("models/canary.glb")).err().map(|e| e.to_string()),
            floptle_scene::load(&root.join("scenes/canary.ron")).err().map(|e| e.to_string()),
            floptle_audio::decode::load_clip(&root.join("audio/canary.wav")).err(),
            floptle_shader::text::parse(&body).err().map(|e| e.message),
        ];
        assert!(
            floptle_assets::load_texture(&root.join("textures/canary.png")).is_none(),
            "a text file decoded as an image"
        );
        for (i, e) in said.iter().enumerate() {
            let e = e.as_deref().unwrap_or_else(|| panic!("loader {i} accepted a text file"));
            assert!(!e.contains(CANARY), "loader {i} quoted the file: {e}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// **A joined run keeps real time; a plain run keeps none.** Five paced
    /// waits at 20 ms take at least the four periods between them; five unpaced
    /// waits take nothing.
    /// A run that ended with terrain still generating says so: it tested a
    /// world that was not finished. A run that waited says how long; one that
    /// never waited says nothing.
    #[test]
    fn the_terrain_hold_is_reported_and_an_unfinished_world_is_named() {
        let secs = std::time::Duration::from_secs_f32;
        let unfinished = TerrainHold { held: secs(120.0), still_busy: true }.line().unwrap();
        assert!(unfinished.contains("still running") && unfinished.contains("not finished"), "{unfinished}");
        let waited = TerrainHold { held: secs(12.5), still_busy: false }.line().unwrap();
        assert!(waited.contains("12.5s"), "{waited}");
        assert_eq!(TerrainHold::default().line(), None);
    }

    #[test]
    fn the_pacer_holds_a_step_to_its_period_and_an_unpaced_loop_to_nothing() {
        let period = std::time::Duration::from_millis(20);
        let mut paced = Pacer::new(Some(period));
        let began = std::time::Instant::now();
        for _ in 0..5 {
            paced.wait();
        }
        let took = began.elapsed();
        assert!(took >= period * 4, "five paced waits took {took:?}, under four periods");

        let mut free = Pacer::new(None);
        let began = std::time::Instant::now();
        for _ in 0..5 {
            free.wait();
        }
        assert!(began.elapsed() < period, "an unpaced loop slept");

        // Behind schedule — a step that took three periods — the pacer gives
        // the time up rather than firing three steps back to back.
        let mut late = Pacer::new(Some(period));
        std::thread::sleep(period * 3);
        let began = std::time::Instant::now();
        late.wait();
        assert!(began.elapsed() < period / 2, "a late wait blocked");
        late.wait();
        assert!(began.elapsed() >= period, "the step after a late one did not wait its period");
    }

    /// `run` could host a real session and nothing could join
    /// it, so everything that is only true across the wire was untestable
    /// except by a person clicking in a GUI or by two machines.
    ///
    /// The assertion that matters is the second one. A ghost that connects and
    /// sees nothing is the failure this whole thing exists to catch — it is what
    /// an interest-management bug looks like, and it reads exactly like success
    /// if all you check is that a client joined.
    #[test]
    fn a_headless_client_joins_the_session_the_project_hosts_and_is_sent_the_world() {
        let d = std::env::temp_dir().join(format!(
            "flrun-ghosts-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("scenes")).unwrap();
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::write(
            d.join("project.ron"),
            "(title: Some(\"t\"), entry_scene: Some(\"scenes/first.ron\"))",
        )
        .unwrap();
        // Neither `port` nor `relay`: the in-process loopback harness, which is
        // the shape this verb can stand up with no window and no socket.
        std::fs::write(d.join("scripts/host.lua"), "function start() net.host{} end\n").unwrap();
        std::fs::write(
            d.join("scenes/first.ron"),
            "(name: \"s\", nodes: [\
               (name: \"Host\", scripts: [(kind: \"host\")]), \
               (name: \"Crate\", net: Some(())), \
               (name: \"Barrel\", net: Some(()))\
             ])",
        )
        .unwrap();

        let mut ed = crate::Editor {
            console: ConsoleState { mirror_to_stderr: false, ..Default::default() },
            ..Default::default()
        };
        ed.open_project(d.clone());
        ed.toggle_play();
        assert!(ed.playing, "the fixture must enter play mode");

        let mut ghosts: Vec<Ghost> = Vec::new();
        // Long enough for the script to host, two clients to be admitted one
        // per step, and the first snapshots to land.
        for _ in 0..180 {
            ed.pump_world_streaming();
            ed.play_step(DT, true);
            pump_ghosts(&mut ed, &mut ghosts, 2);
        }

        assert_eq!(ghosts.len(), 2, "both clients should have been stood up");
        assert!(
            ghosts.iter().all(|g| g.session.is_connected()),
            "a client could not reach a session the project is hosting: {}",
            ghosts_line(&ghosts)
        );
        // The world reached them. Without this the test passes on a server that
        // accepts connections and replicates nothing.
        for (i, g) in ghosts.iter().enumerate() {
            assert!(
                g.receiving() >= 2,
                "ghost {i} was sent {} replicated node(s) of the 2 in the scene — a client \
                 that joins and is told nothing is the bug this exists to catch",
                g.receiving()
            );
        }
        // …and the report says so in words a caller believes without checking.
        let line = ghosts_line(&ghosts);
        assert!(line.contains("2 of 2"), "{line}");
        assert!(!line.contains("NONE connected"), "{line}");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// The acceptance test `floptle run` exists to make possible, and the one
    /// that says the number above measures what it claims to.
    ///
    /// `net.setRelevant(node, peer, false)` is the whole promise — the
    /// cheat-resistance of a hidden-role game is *defined* by what a client is
    /// not sent — and only a client can check it.
    ///
    /// It is also what proves the report is honest. Counting the ids a client
    /// bound locally would answer the same for both peers here, because both
    /// loaded the same scene file; only counting what each was actually sent
    /// can tell them apart.
    #[test]
    fn a_node_hidden_from_one_client_is_missing_from_that_clients_wire_and_no_ones_else() {
        let d = std::env::temp_dir().join(format!(
            "flrun-relevancy-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("scenes")).unwrap();
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::write(
            d.join("project.ron"),
            "(title: Some(\"t\"), entry_scene: Some(\"scenes/first.ron\"))",
        )
        .unwrap();
        // Host, then hide the Secret from the first peer to arrive and nobody
        // else. Done once, on the frame the second peer shows up, so the two
        // clients differ by exactly one decision.
        std::fs::write(
            d.join("scripts/host.lua"),
            "local done = false\n\
             function start() net.host{} end\n\
             function update()\n\
             \x20 if done then return end\n\
             \x20 local p = net.peers()\n\
             \x20 if #p < 2 then return end\n\
             \x20 net.setRelevant(find(\"Secret\"), p[1], false)\n\
             \x20 done = true\n\
             end\n",
        )
        .unwrap();
        std::fs::write(
            d.join("scenes/first.ron"),
            "(name: \"s\", nodes: [\
               (name: \"Host\", scripts: [(kind: \"host\")]), \
               (name: \"Secret\", net: Some(())), \
               (name: \"Common\", net: Some(()))\
             ])",
        )
        .unwrap();

        let mut ed = crate::Editor {
            console: ConsoleState { mirror_to_stderr: false, ..Default::default() },
            ..Default::default()
        };
        ed.open_project(d.clone());
        ed.toggle_play();
        assert!(ed.playing);

        let mut ghosts: Vec<Ghost> = Vec::new();
        for _ in 0..240 {
            ed.pump_world_streaming();
            ed.play_step(DT, true);
            pump_ghosts(&mut ed, &mut ghosts, 2);
        }
        assert_eq!(ghosts.len(), 2);

        let sent: Vec<usize> = ghosts.iter().map(|g| g.receiving()).collect();
        assert!(
            sent[0] < sent[1],
            "the peer the Secret was hidden from must be sent LESS than the peer it was not: \
             {sent:?} — a report that cannot tell these two apart cannot verify a hidden-role \
             game at all"
        );
        assert_eq!(sent[1], 2, "the other client must still be sent both nodes: {sent:?}");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn seconds_and_frames_meet_at_the_tick_rate() {
        assert_eq!(Span::Frames(90).steps(60.0), 90);
        assert_eq!(Span::Seconds(1.5).steps(60.0), 90, "1.5s at 60 Hz is 90 steps");
        assert_eq!(Span::Seconds(0.0).steps(60.0), 1, "a span nobody can measure is still a step");
    }

    /// **The summary reports time that was simulated**.
    ///
    /// A run whose session is paused — which is what the Play-start terrain hold
    /// makes it until the ground exists — steps its whole span with `dt = 0`.
    /// The verb used to publish `steps × DT` regardless, so the report of a run
    /// that simulated nothing at all was "3600 step(s), 60.00s of simulated
    /// time — nothing raised": a confident answer, at exit 0, that sends the
    /// reader looking for a bug in their game rather than at the runner.
    #[test]
    fn a_run_that_advanced_nothing_does_not_report_the_span_it_was_asked_for() {
        // 3600 steps at 60 Hz is a minute — and the clock did not move.
        let stuck = summary_line(3600, 3600, 0.0, 60.0, 0, 0);
        assert!(stuck.contains("0.00s of simulated time"), "{stuck}");
        assert!(
            !stuck.contains("60.00s of simulated time"),
            "it must not publish the span it was asked for as though it ran it: {stuck}"
        );
        assert!(stuck.contains("PAUSED"), "and it has to SAY the session was paused: {stuck}");
        assert!(stuck.contains("60.00s"), "…naming how much was stepped without advancing: {stuck}");

        // A run that really did advance reads exactly as it did before.
        let good = summary_line(3600, 3600, 60.0, 60.0, 0, 0);
        assert_eq!(good, "ran 3600 step(s), 60.00s of simulated time — nothing raised");

        // Half paused, half not: both facts, one line.
        let half = summary_line(120, 120, 1.0, 2.0, 1, 2);
        assert!(half.contains("1.00s of simulated time"), "{half}");
        assert!(half.contains("PAUSED for 1.00s"), "{half}");
        assert!(half.contains("1 error(s), 2 warning(s)"), "{half}");

        // Ending early and pausing are different things and both get said.
        let early = summary_line(40, 120, 0.0, 40.0 * DT, 0, 0);
        assert!(early.contains("the session ended after 40 of 120"), "{early}");
        assert!(early.contains("PAUSED"), "{early}");
    }

    /// **The percentile names a frame that happened.** Nearest rank, so every
    /// figure printed is a sample and not an average of two.
    #[test]
    fn a_percentile_is_one_of_the_samples() {
        // 1..=100, so the p-th percentile is the number p.
        let s: Vec<f32> = (1..=100).map(|i| i as f32).collect();
        assert_eq!(pct(&s, 0.50), 50.0);
        assert_eq!(pct(&s, 0.95), 95.0);
        assert_eq!(pct(&s, 0.99), 99.0);
        assert_eq!(pct(&s, 1.0), 100.0, "p100 is the worst step, not one past the end");
        assert_eq!(pct(&s, 0.0), 1.0, "p0 is the first sample, not an index of -1");

        // Short runs must not index out of bounds either way.
        assert_eq!(pct(&[7.0], 0.95), 7.0);
        assert_eq!(pct(&[], 0.95), 0.0, "no steps, no percentile");
    }

    /// **p95 is not the mean, and that is the whole reason it is reported.**
    ///
    /// The distribution here is the shape a real game has: mostly
    /// cheap, with a tail. A mean reads as comfortable; p95 does not, and a VM
    /// comparison that averaged its frames would call a collector pause a pass.
    /// **The breakdown says what the step was made of, and whether it kept
    /// up.** Four steps: two inside the tick, two over it. One script ran in
    /// every step, another in one step only — its p50 is zero, not its one
    /// sample, because the steps it skipped cost it nothing.
    #[test]
    fn the_breakdown_names_the_costliest_bucket_and_script_and_counts_the_overload() {
        use floptle_core::profile::{Bucket, FrameProfile};
        let mut c = Timing::new(4);
        for (i, ms) in [10.0f32, 30.0, 12.0, 25.0].into_iter().enumerate() {
            let mut p = FrameProfile::default();
            p.enable(true);
            p.record(Bucket::Physics, ms * 0.5);
            p.record(Bucket::Mirror, 0.25);
            p.record_script("enemy", ms * 0.25);
            if i == 1 {
                p.record_script("spawner", 9.0);
            }
            c.push(ms, true, &p);
        }
        c.nodes = 1361;
        assert_eq!(c.overloaded(), 2);
        let lines = breakdown_lines(&c);
        let all = lines.join("\n");
        assert!(all.contains("overloaded: 2 of 4 step(s)"), "{all}");
        assert!(all.contains("16.7 ms tick slice"), "{all}");
        let buckets = lines.iter().find(|l| l.contains("by bucket")).expect(&all);
        assert!(buckets.contains("physics 6.00/15.00 · mirror 0.25/0.25"), "{buckets}");
        let scripts = lines.iter().find(|l| l.contains("by script")).expect(&all);
        assert!(scripts.contains("enemy 3.00/7.50 · spawner 0.00/9.00"), "{scripts}");
        assert!(all.contains("nodes: 1361"), "{all}");
    }

    #[test]
    fn the_tail_is_visible_where_a_mean_would_hide_it() {
        // Every figure distinct, so the line cannot pass by printing the wrong
        // one in the right place — which is the mistake this test was written
        // to catch, and did not until the numbers stopped colliding.
        let mut c = Timing::new(100);
        for (n, ms) in [(50, 1.0f32), (45, 2.0), (4, 8.0), (1, 21.0)] {
            for _ in 0..n {
                c.push(ms, true, &Default::default());
            }
        }
        assert_eq!(c.mean(), 1.93, "the mean of this run reads like a 2 ms frame");
        let sorted = c.sorted();
        assert_eq!(pct(&sorted, 0.50), 1.0);
        assert_eq!(pct(&sorted, 0.95), 2.0);
        assert_eq!(pct(&sorted, 0.99), 8.0, "…and one frame in a hundred took eight");
        assert_eq!(pct(&sorted, 1.0), 21.0);

        // The line says which is which. A figure printed under the wrong label
        // is a wrong answer at exit 0, and this whole verb exists to not give
        // one of those.
        let line = timing_line(&c);
        assert!(line.contains("over 100 simulating step(s)"), "{line}");
        assert!(line.contains("p50 1.00 ms"), "{line}");
        assert!(line.contains("p95 2.00 ms"), "{line}");
        assert!(line.contains("p99 8.00 ms"), "{line}");
        assert!(line.contains("max 21.00 ms"), "{line}");
        assert!(line.contains("mean 1.93 ms"), "{line}");
    }

    /// A step the clock did not move is not a frame, one layer down.
    ///
    /// The Play-start terrain hold steps with `dt = 0`. Those steps are cheap,
    /// and worse, how many of them there are depends on the terrain worker — so
    /// letting them into the distribution both understates the frame cost and
    /// makes two runs of the same project incomparable, which is precisely what
    /// a timing probe is for.
    #[test]
    fn the_loading_hold_is_excluded_and_said_out_loud() {
        let mut c = Timing::new(20);
        // Ten paused steps: cheap, and not the game.
        for _ in 0..10 {
            c.push(0.01, false, &Default::default());
        }
        // Ten real ones at 5 ms.
        for _ in 0..10 {
            c.push(5.0, true, &Default::default());
        }
        assert_eq!(c.paused, 10);
        assert_eq!(c.sorted().len(), 10, "only the simulating steps are samples");
        assert_eq!(c.mean(), 5.0, "the hold must not drag the mean towards zero");
        assert_eq!(pct(&c.sorted(), 0.95), 5.0);

        let line = timing_line(&c);
        assert!(line.contains("over 10 simulating step(s)"), "{line}");
        assert!(line.contains("p95 5.00 ms"), "{line}");
        assert!(line.contains("10 paused step(s) not counted"), "{line}");
    }

    /// …and a run that simulated nothing says that, rather than reporting a
    /// frame cost of zero. A zero here would read as "free", and this file's
    /// whole argument is that a number nobody measured must not look like one
    /// somebody did.
    #[test]
    fn a_run_that_never_advanced_reports_no_timing_rather_than_zeroes() {
        let mut c = Timing::new(4);
        for _ in 0..4 {
            c.push(0.02, false, &Default::default());
        }
        let line = timing_line(&c);
        assert!(line.contains("nothing to time"), "{line}");
        assert!(line.contains("all 4 step(s)"), "{line}");
        assert!(!line.contains("p95"), "there is no p95 to print: {line}");
    }

    /// **Samples arrive unsorted and the report must not care.** `sorted()`
    /// works on a copy so the recorded order survives; a percentile taken off
    /// the raw order would report whichever step happened to be at that index.
    #[test]
    fn the_order_the_steps_ran_in_is_kept() {
        let mut c = Timing::new(4);
        for ms in [9.0, 1.0, 5.0, 3.0] {
            c.push(ms, true, &Default::default());
        }
        assert_eq!(c.sorted(), vec![1.0, 3.0, 5.0, 9.0]);
        assert_eq!(c.samples, vec![9.0, 1.0, 5.0, 3.0], "the run's own order is not destroyed");
        assert_eq!(pct(&c.sorted(), 0.5), 3.0);
    }

    /// **A run is the same length twice.** The whole value of this verb is being
    /// able to say "this raised" and be believed, which a wall clock would take
    /// away — two runs of one project would disagree about how far they got.
    #[test]
    fn the_span_does_not_depend_on_how_fast_the_machine_is() {
        let a = Span::Seconds(2.0).steps(60.0);
        let b = Span::Seconds(2.0).steps(60.0);
        assert_eq!(a, b);
        assert_eq!(a, 120);
    }

    /// `--fps 144` steps 144 frames a simulated second, and `--frame-jitter`
    /// varies them within its bound, the same way for the same seed.
    #[test]
    fn a_pace_steps_its_rate_and_jitters_reproducibly() {
        let p = Pace { fps: 144.0, ..Default::default() };
        assert_eq!(Span::Seconds(1.0).steps(p.fps), 144);
        assert!((p.dt(7) - 1.0 / 144.0).abs() < 1e-7);
        let j = Pace { fps: 144.0, jitter_ms: 2.0, seed: 9 };
        let a: Vec<f32> = (0..50).map(|n| j.dt(n)).collect();
        let b: Vec<f32> = (0..50).map(|n| j.dt(n)).collect();
        assert_eq!(a, b, "the same seed is the same run");
        assert!(a.iter().all(|d| (d - 1.0 / 144.0).abs() <= 0.002 + 1e-6), "within ±2 ms");
        assert!(a.windows(2).any(|w| w[0] != w[1]), "and it does vary");
        let c: Vec<f32> = (0..50).map(|n| Pace { seed: 10, ..j }.dt(n)).collect();
        assert_ne!(a, c, "another seed is another run");
    }

    /// At 144 frames a second with ticks at 60, a body moving steadily is
    /// drawn further along on every frame: its transform is interpolated
    /// between ticks rather than standing still for two frames and jumping.
    #[test]
    fn frames_between_ticks_show_the_body_moving_on() {
        use floptle_core::math::{DVec3, Quat, Vec3};
        let mut ed = crate::Editor::default();
        let e = ed.world.spawn();
        ed.world.insert(
            e,
            floptle_core::transform::Transform { translation: DVec3::ZERO, rotation: Quat::IDENTITY, scale: Vec3::ONE },
        );
        ed.world.insert(e, floptle_core::RigidBody { gravity: false, two_d: true, ..Default::default() });
        ed.toggle_play();
        ed.sim.as_mut().unwrap().set_body_velocity(e.index(), Vec3::new(3.0, 0.0, 0.0));
        let pace = Pace { fps: 144.0, ..Default::default() };
        let mut last = f64::MIN;
        let t0 = ed.play_t;
        for frame in 0..Span::Seconds(1.0).steps(pace.fps) {
            ed.play_step(pace.dt(frame), true);
            let x = floptle_core::world_transform(&ed.world, e).translation.x;
            if frame > 1 {
                assert!(x > last, "frame {frame}: drawn at {x:.4}, not past {last:.4}");
            }
            last = x;
        }
        assert!((ed.play_t - t0 - 1.0).abs() < 0.02, "a second of game time: {}", ed.play_t - t0);
    }
}
