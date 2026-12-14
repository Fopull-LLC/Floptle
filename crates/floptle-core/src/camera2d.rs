//! How a 2D camera follows. Attached to an orthographic Camera node.
//!
//! The rule every 2D game writes: chase the target, but not exactly, not off the
//! edge of the level, and shake when something hits. In this order:
//!
//! 1. **Dead zone.** The camera does not move until the target leaves a box
//!    around it; otherwise every footstep reads as the world wobbling.
//! 2. **Smoothing.** The remainder is approached exponentially, not by a
//!    fraction per frame — `lerp(a, b, k * dt)` lags differently at 30 and 144.
//! 3. **Limits.** The result is clamped to the level's bounds.
//! 4. **Shake**, added after all of that and not fed back.
//!
//! Step 4 is why the camera keeps [`Camera2D::pos`] of its own rather than
//! reading its node's transform each frame: a shake written into the transform
//! and read back is a shake the follow then chases and the limits then clamp.

pub use crate::camera_rooms::{CameraRoom, Room, TransitionRule, TransitionStyle};
use crate::math::DVec2;

/// A section's name, its rooms' rectangles, and their maximal rectangles.
pub type SectionShape = (String, Vec<[f64; 4]>, Vec<[f64; 4]>);

/// Seconds a section transition takes unless the camera says otherwise.
pub const DEFAULT_TRANSITION_SECONDS: f32 = 0.5;

/// A transition in progress: from a section crossing, or from a script's
/// `camera.transition`.
#[derive(Clone, Debug, PartialEq)]
pub struct TransitionRun {
    pub style: TransitionStyle,
    pub seconds: f32,
    /// Seconds since it began (after any wait for its callback).
    pub t: f32,
    /// Where the camera was when the motion began, for a glide or a move.
    pub from: Option<DVec2>,
    /// A script function to run at the moment the screen allows it: when a
    /// cover has filled the screen, and at once for every other style. The
    /// camera holds still for the frame that runs it, so whatever it does (a
    /// door moving the player) has happened before the camera moves on.
    pub callback: Option<u64>,
    /// Has the callback been handed to the host, and is the camera holding
    /// for it this frame?
    pub fired: bool,
    pub waiting: bool,
    /// Has the camera made its jump (a cover past half way, a reveal, a cut)?
    pub cut: bool,
    /// The colour, when the script gave one.
    pub color: Option<[f32; 4]>,
}

impl TransitionRun {
    pub fn new(style: TransitionStyle, seconds: f32, callback: Option<u64>, color: Option<[f32; 4]>) -> Self {
        let seconds = if seconds.is_finite() { seconds.clamp(0.0, 30.0) } else { DEFAULT_TRANSITION_SECONDS };
        Self { style, seconds, t: 0.0, from: None, callback, fired: false, waiting: false, cut: false, color }
    }
}

/// Follow behaviour for an orthographic camera. Additive — a camera without one
/// is exactly the camera that existed before.
#[derive(Clone, Debug, PartialEq)]
pub struct Camera2D {
    /// Name of the node to follow. Empty means the camera stays where it is put
    /// — which is still useful, because the limits and the shake work without a
    /// target.
    pub follow: String,
    /// Seconds to close the gap. `0` snaps.
    ///
    /// Read as a time constant, not a speed: after `smoothing` seconds the
    /// camera has closed about 63% of the distance, whatever the frame rate.
    pub smoothing: f32,
    /// Half-size of the box the target may move inside before the camera moves
    /// at all, in world units. `[0, 0]` follows exactly.
    pub dead_zone: [f32; 2],
    /// Clamp the camera to a rectangle of the world.
    pub limits_on: bool,
    pub limit_min: [f32; 2],
    pub limit_max: [f32; 2],
    /// Land the drawn camera position on a whole pixel of this many per world
    /// unit. `0` is off.
    ///
    /// The number is `camera.pixelsPerUnit()` — a sprite drawn at 32 pixels per
    /// unit wants `32`. Without it a camera that stops between two pixels
    /// resamples every sprite in the scene by a fraction of one, and pixel art
    /// shimmers along its edges while nothing in the scene is moving. Every 2D
    /// project ends up writing this by hand, against a constant the engine
    /// already knows.
    ///
    /// Applied to what is drawn and not to [`pos`](Self::pos), for the same
    /// reason the shake is: the follow has to keep its sub-pixel place or the
    /// rounding is re-applied to an already-rounded number every frame and the
    /// camera cannot creep at less than a pixel per frame at all.
    pub pixel_snap: f32,
    /// How far ahead of the target to look, in world units per axis: the
    /// camera leads the way the target last moved, so a player running right
    /// sees more of what is coming than of what is behind. `[0, 0]` is off.
    pub look_ahead: [f32; 2],
    /// Nodes carrying this tag are rooms. The camera keeps its view inside the
    /// room the target is in, and glides to the next one as the target crosses
    /// into it. A room is the area of the tile layers it is, or holds. Empty is
    /// off.
    pub room_tag: String,
    /// Keep pixel art pixel-perfect: the art's pixels per world unit (`0` is
    /// off). The camera's height is held at the nearest value where each art
    /// pixel covers a whole number of screen pixels, so no pixel draws two
    /// wide beside one drawn three, and the pixel snap is set to match.
    pub art_pixels: f32,
    /// The height the camera was asked for, by its author or a script, which
    /// the pixel-perfect one is rounded from. Live state.
    pub zoom_asked: Option<f32>,
    /// The height last written, to tell a script's own write from ours.
    pub zoom_written: Option<f32>,
    /// When the view is too big for the part of a section the target is in,
    /// zoom in until it fits, and never out past the height the camera was
    /// given. Off, the camera centres on the axis that does not fit.
    pub auto_zoom: bool,
    /// How the camera crosses from one section to another, where no rule in
    /// [`transition_rules`](Self::transition_rules) says otherwise.
    pub transition: TransitionStyle,
    /// Seconds a transition takes.
    pub transition_seconds: f32,
    /// The colour a cover or reveal fills the screen with, RGBA.
    pub transition_color: [f32; 4],
    /// The transition for particular pairs of sections. The first rule that
    /// matches wins.
    pub transition_rules: Vec<TransitionRule>,

    // ---- live state, never saved ----
    /// Where the follow has got to. Seeded from the node's transform the first
    /// time it steps ([`started`]), then owned by this component.
    ///
    /// [`started`]: Camera2D::started
    pub pos: DVec2,
    /// Has `pos` been seeded?
    pub started: bool,
    /// Current shake strength in world units, and how much of it is left to
    /// spend. Set by `node:shake(...)`; decays on its own.
    pub shake_amp: f32,
    pub shake_left: f32,
    pub shake_total: f32,
    /// Everything the last frame added on top of [`pos`](Self::pos) before
    /// writing the transform — the shake, and the pixel snap.
    ///
    /// Kept because that sum is written into the node's transform and the
    /// transform is what a re-seed reads back. Without it, adopting the camera's
    /// current position mid-shake bakes that frame's shake into the follow —
    /// permanently, and asymmetrically at a world limit, which is exactly the
    /// drift this module is arranged to avoid. The snap is in it for the same
    /// reason: a rounding read back as a position is a rounding applied to an
    /// already-rounded number, every frame, forever.
    pub last_shake: DVec2,
    /// Where the camera was last drawn, which is what its transform holds
    /// until something else writes it. A transform that no longer says this
    /// was moved by a script, and is read as it is.
    pub last_out: Option<DVec2>,
    /// Half the size of what the camera shows, in world units, this frame.
    /// The limits keep the VIEW inside them, so they need to know how far it
    /// reaches either side of the centre. Set by [`step_all_view`].
    pub view_half: DVec2,
    /// The rooms this frame, each a world rectangle and its section. Set by
    /// [`step_all_view`].
    pub rooms: Vec<Room>,
    /// The room the camera is keeping to, once the target has entered one —
    /// a room with no section. See [`section`](Self::section) for the rest.
    pub room: Option<[f64; 4]>,
    /// The section the camera is keeping to, once the target has entered one
    /// of its rooms.
    pub section: Option<String>,
    /// The current section's rooms and their maximal rectangles, kept until
    /// the rooms change.
    pub shape: Option<SectionShape>,
    /// The auto-zoom applied, as a fraction of the authored view height, and
    /// the one this frame wants. `1` is the authored zoom.
    pub zoom_fit: f64,
    pub zoom_goal: f64,
    /// The authored height auto-zoom works from, and the height it last wrote.
    pub zoom_base: Option<f32>,
    pub zoom_fit_written: Option<f32>,
    /// The transition playing, if one is.
    pub run: Option<TransitionRun>,
    /// Script callbacks whose moment has come: the host runs these and the
    /// camera carries on the frame after. See [`TransitionRun::callback`].
    pub due: Vec<u64>,
    /// Where the target was last frame, to tell which way it is going.
    pub last_target: Option<DVec2>,
    /// The look-ahead this frame, eased towards the way the target moves.
    pub lead: DVec2,
}

impl Default for Camera2D {
    fn default() -> Self {
        Self {
            follow: String::new(),
            smoothing: 0.15,
            dead_zone: [0.0, 0.0],
            limits_on: false,
            limit_min: [0.0, 0.0],
            limit_max: [0.0, 0.0],
            pixel_snap: 0.0,
            pos: DVec2::ZERO,
            started: false,
            shake_amp: 0.0,
            shake_left: 0.0,
            shake_total: 0.0,
            view_half: DVec2::ZERO,
            last_shake: DVec2::ZERO,
            last_out: None,
            look_ahead: [0.0, 0.0],
            room_tag: String::new(),
            art_pixels: 0.0,
            zoom_asked: None,
            zoom_written: None,
            auto_zoom: false,
            transition: TransitionStyle::Glide,
            transition_seconds: DEFAULT_TRANSITION_SECONDS,
            transition_color: [0.0, 0.0, 0.0, 1.0],
            transition_rules: Vec::new(),
            rooms: Vec::new(),
            room: None,
            section: None,
            shape: None,
            zoom_fit: 1.0,
            zoom_goal: 1.0,
            zoom_base: None,
            zoom_fit_written: None,
            run: None,
            due: Vec::new(),
            last_target: None,
            lead: DVec2::ZERO,
        }
    }
}

/// Is this node an **orthographic camera** — the only thing a 2D camera rule
/// may drive?
pub fn is_ortho_camera(world: &crate::ecs::World, e: crate::ecs::Entity) -> bool {
    matches!(world.get::<crate::matter::Matter>(e), Some(crate::matter::Matter::Camera { ortho: true, .. }))
}

/// How fast a shake oscillates, in cycles per second.
///
/// Fixed rather than exposed: a shake is a *feel*, and the two numbers people
/// actually want to say are how hard and how long. A frequency knob mostly
/// produces shakes that read as a vibration or as a slow drift.
const SHAKE_HZ: f64 = 27.0;

impl Camera2D {
    /// Start (or restart) a shake. Restarting takes the **stronger** of the two
    /// rather than adding, so a script that shakes every frame while something
    /// is exploding does not build an unbounded shake.
    pub fn shake(&mut self, amount: f32, seconds: f32) {
        // Infinity and NaN are refused rather than clamped. `shake_left / shake_total`
        // with both infinite is NaN, `NaN.clamp(0, 1)` is NaN (clamp guards the
        // bounds, not the value), and the camera is then at NaN for the rest of
        // the session with nothing to put it back.
        if !amount.is_finite() || !seconds.is_finite() {
            return;
        }
        let amount = amount.max(0.0);
        let seconds = seconds.max(0.0);
        if amount <= 0.0 || seconds <= 0.0 {
            return;
        }
        // Strength takes the louder of the two and time takes the longer, always
        // and independently. Letting a strong short one replace the time as well
        // meant a bang during a three-second rumble ended the rumble after a
        // tenth of a second, which reads as the bang having cancelled it.
        self.shake_amp = self.shake_amp.max(amount);
        self.shake_left = self.shake_left.max(seconds);
        self.shake_total = self.shake_total.max(self.shake_left);
    }

    /// The transition for crossing from section `from` to `to` (empty = a room
    /// with no section): the first matching rule, or the camera's own.
    pub fn transition_between(&self, from: &str, to: &str) -> (TransitionStyle, f32) {
        for r in &self.transition_rules {
            if r.matches(from, to) {
                let secs = if r.seconds > 0.0 { r.seconds } else { self.transition_seconds };
                return (r.style, secs);
            }
        }
        (self.transition, self.transition_seconds)
    }

    /// Start a transition from a script (a door): `callback` is run when the
    /// screen allows — under a full cover, at once otherwise. A transition
    /// already playing is replaced, and its callback, if it had not run yet,
    /// runs now rather than never.
    pub fn begin_transition(
        &mut self,
        style: TransitionStyle,
        seconds: Option<f32>,
        color: Option<[f32; 4]>,
        callback: Option<u64>,
    ) {
        if let Some(old) = self.run.take()
            && let Some(cb) = old.callback
            && !old.fired
        {
            self.due.push(cb);
        }
        self.run = Some(TransitionRun::new(style, seconds.unwrap_or(self.transition_seconds), callback, color));
    }

    /// Is a transition playing? A game reads this to hold its player still
    /// while the screen changes.
    pub fn transitioning(&self) -> bool {
        self.run.is_some()
    }

    /// The colour over the screen this frame, alpha included, while a cover or
    /// reveal plays.
    pub fn cover(&self) -> Option<[f32; 4]> {
        let r = self.run.as_ref()?;
        let a = match r.style {
            TransitionStyle::Cover => {
                let half = (r.seconds * 0.5).max(1e-4);
                if r.cut { 1.0 - (r.t - half) / half } else { r.t / half }
            }
            TransitionStyle::Reveal => {
                if r.cut { 1.0 - r.t / r.seconds.max(1e-4) } else { 1.0 }
            }
            _ => return None,
        };
        let mut c = r.color.unwrap_or(self.transition_color);
        c[3] *= a.clamp(0.0, 1.0);
        Some(c)
    }

    /// The current section's maximal rectangles, worked out again only when
    /// its rooms change.
    pub fn section_shape(&mut self, section: &str) -> Vec<[f64; 4]> {
        let rects: Vec<[f64; 4]> = self.rooms.iter().filter(|r| r.section == section).map(|r| r.rect).collect();
        if let Some((s, r, m)) = &self.shape
            && s == section
            && *r == rects
        {
            return m.clone();
        }
        let m = crate::camera_rooms::maximal_rects(&rects);
        self.shape = Some((section.to_string(), rects, m.clone()));
        m
    }

    /// Play one frame of the running transition towards `aim`. True when the
    /// transition placed the camera itself this frame, so the follow must not.
    fn advance_run(&mut self, aim: DVec2, dt: f32) -> bool {
        let Some(mut run) = self.run.take() else { return false };
        let dt = dt.max(0.0);
        // A callback handed over last frame has run by now, in this frame's
        // scripts.
        run.waiting = false;
        let half = run.seconds * 0.5;
        let moment = match run.style {
            TransitionStyle::Cover => run.t >= half,
            _ => true,
        };
        if moment
            && !run.fired
            && let Some(cb) = run.callback
        {
            self.due.push(cb);
            run.fired = true;
            run.waiting = true;
            self.run = Some(run);
            return true;
        }
        let (placed, done) = match run.style {
            TransitionStyle::Cut => {
                self.pos = aim;
                run.cut = true;
                (true, true)
            }
            TransitionStyle::Glide | TransitionStyle::Move => {
                let from = *run.from.get_or_insert(self.pos);
                run.t += dt;
                let s = if run.seconds <= 1e-6 { 1.0 } else { (run.t / run.seconds).clamp(0.0, 1.0) as f64 };
                let e = if run.style == TransitionStyle::Glide { s * s * (3.0 - 2.0 * s) } else { s };
                self.pos = from + (aim - from) * e;
                (true, s >= 1.0)
            }
            TransitionStyle::Cover => {
                if run.cut {
                    run.t += dt;
                    (false, run.t >= run.seconds)
                } else if run.t >= half {
                    // Covered: the jump nobody sees.
                    self.pos = aim;
                    run.cut = true;
                    (true, run.seconds <= 1e-6)
                } else {
                    // Filling: the old view holds still under the colour.
                    run.t = (run.t + dt).min(half);
                    (true, false)
                }
            }
            TransitionStyle::Reveal => {
                if run.cut {
                    run.t += dt;
                    (false, run.t >= run.seconds)
                } else {
                    self.pos = aim;
                    run.cut = true;
                    (true, run.seconds <= 1e-6)
                }
            }
        };
        if !done {
            self.run = Some(run);
        }
        placed
    }

    /// True while the shake still has something to spend.
    pub fn shaking(&self) -> bool {
        self.shake_left > 0.0 && self.shake_amp > 0.0
    }

    /// Advance the follow one frame and return **where to draw the camera**:
    /// the followed position plus this frame's shake.
    ///
    /// `target` is `None` when nothing is being followed (or the named node is
    /// gone), in which case the camera holds its place — and is still clamped
    /// and still shakes.
    ///
    /// `t` is the play clock. The shake is a function of it rather than of a
    /// random number so that two machines simulating the same frame see the
    /// same camera, and so a replay looks like what happened.
    pub fn step(&mut self, here: DVec2, target: Option<DVec2>, dt: f32, t: f64) -> DVec2 {
        // `here` carries last frame's shake and snap, when it is still what
        // was written to the transform, and that has to come back off before
        // it is read as a position. A transform a script has written since is
        // a fresh position with nothing of ours in it: taking last frame's
        // rounding off that moved a script-driven camera by a different
        // fraction of a pixel every frame.
        let unshaken = if self.last_out.is_some_and(|o| (o - here).length_squared() < 1e-18) {
            here - self.last_shake
        } else {
            here
        };
        if !self.started {
            self.pos = unshaken;
            self.started = true;
        }
        // **Nothing to follow? Then the position is somebody else's.** A script
        // driving the camera by hand, a cutscene, the author's own placement —
        // all of them set the transform, and a component that owned the position
        // regardless would silently stomp them after the scripts had run. That
        // is what made asking for a screen shake take the camera away from
        // whatever was moving it. With no target we adopt the position and only
        // clamp and shake it.
        if target.is_none() {
            self.pos = unshaken;
            // A transition still runs its course with nothing to follow: a
            // script driving the camera by hand can cover the screen too.
            let here = self.pos;
            self.advance_run(here, dt);
            self.zoom_goal = 1.0;
        }
        if let Some(raw) = target {
            // 0. Look-ahead: lead the way the target is moving, and keep
            // leading that way while it stands still, so stopping does not
            // swing the view back. Eased over half a second, or the view
            // lurches every time the player turns round.
            let mut target = raw;
            let dt64 = dt.max(0.0) as f64;
            if let Some(prev) = self.last_target
                && dt64 > 0.0
            {
                let v = (raw - prev) / dt64;
                for i in 0..2 {
                    let reach = self.look_ahead[i].max(0.0) as f64;
                    if reach > 0.0 && v[i].abs() > 0.5 {
                        let goal = reach * v[i].signum();
                        let k = 1.0 - (-dt64 / 0.5).exp();
                        self.lead[i] += (goal - self.lead[i]) * k;
                    } else if reach <= 0.0 {
                        self.lead[i] = 0.0;
                    }
                }
            }
            self.last_target = Some(raw);
            target += self.lead;
            // The room the target stands in. Leaving every room keeps the last
            // one, so a gap between two rooms does not let the view drift free.
            //
            // A section the target is still inside is kept even where another
            // room overlaps it, or two sections that overlap would trade the
            // camera back and forth on every frame the target stood in both.
            let before = (self.section.clone(), self.room);
            let inside = |r: &[f64; 4]| raw.x >= r[0] && raw.x <= r[2] && raw.y >= r[1] && raw.y <= r[3];
            let in_section = self
                .section
                .as_ref()
                .is_some_and(|s| self.rooms.iter().any(|r| &r.section == s && inside(&r.rect)));
            if !in_section && let Some(r) = self.rooms.iter().find(|r| inside(&r.rect)) {
                if r.section.is_empty() {
                    self.room = Some(r.rect);
                    self.section = None;
                } else {
                    self.section = Some(r.section.clone());
                    self.room = None;
                }
            }
            // Crossing into another section plays its transition. Between
            // rooms with no section it is the smoothing's glide, as it always
            // was; the very first room is simply where the camera starts.
            let had = before.0.is_some() || before.1.is_some();
            let changed = self.section != before.0 || self.room != before.1;
            let named = before.0.is_some() || self.section.is_some();
            if had && changed && named && self.run.is_none() {
                let (style, secs) =
                    self.transition_between(before.0.as_deref().unwrap_or(""), self.section.as_deref().unwrap_or(""));
                self.run = Some(TransitionRun::new(style, secs, None, None));
            }
            let mut zoom_goal = 1.0;
            if let Some(sec) = self.section.clone() {
                // A section: anywhere in the union of its rooms, never outside.
                let shape = self.section_shape(&sec);
                let authored = self.view_half / self.zoom_fit.max(1e-3);
                let (aim, z) = crate::camera_rooms::section_aim(&shape, raw, target, authored, self.auto_zoom);
                target = aim;
                zoom_goal = z;
            } else if let Some(r) = self.room {
                // Clamped before the smoothing, not after, so a change of room
                // is a glide rather than a cut.
                for i in 0..2 {
                    let half = self.view_half[i].max(0.0);
                    let (lo, hi) = (r[i] + half, r[i + 2] - half);
                    target[i] = if lo <= hi { target[i].clamp(lo, hi) } else { (lo + hi) * 0.5 };
                }
            }
            self.zoom_goal = zoom_goal;
            // A transition moves the camera itself while it plays; the dead
            // zone and the smoothing take over again once it is done.
            let moved = self.advance_run(target, dt);
            // 1. Dead zone: only the part of the gap that leaves the box counts.
            let mut want = self.pos;
            for i in 0..2 {
                let dz = self.dead_zone[i].max(0.0) as f64;
                let d = target[i] - self.pos[i];
                if d > dz {
                    want[i] = target[i] - dz;
                } else if d < -dz {
                    want[i] = target[i] + dz;
                }
            }
            // 2. Smoothing: exponential, so the lag is the same at any frame
            // rate. `1 - e^(-dt/tau)` rather than `k * dt`, which is the version
            // that looks right in the editor and drifts on someone else's machine.
            let tau = self.smoothing.max(0.0) as f64;
            let k = if tau <= 1e-6 { 1.0 } else { 1.0 - (-(dt.max(0.0) as f64) / tau).exp() };
            if !moved {
                self.pos += (want - self.pos) * k;
            }
        }
        // Auto-zoom eases on the same time constant as the follow, so the
        // camera closes in at the pace it moves.
        {
            let tau = self.smoothing.max(0.0) as f64;
            let k = if tau <= 1e-6 { 1.0 } else { 1.0 - (-(dt.max(0.0) as f64) / tau).exp() };
            self.zoom_fit += (self.zoom_goal - self.zoom_fit) * k;
            if (self.zoom_fit - self.zoom_goal).abs() < 1e-6 {
                self.zoom_fit = self.zoom_goal;
            }
        }
        // Whether a limit is holding the camera this frame, rather than the
        // target leading it: the pixel snap below treats the two differently.
        let before_limits = self.pos;
        // In a section the camera itself, not only its aim, stays inside the
        // union. A smoothed camera travels in a straight line, and a straight
        // line between two good views in an L can cross the empty corner; this
        // slides it round the bend instead. A glide or a move between sections
        // is let through: it is on its way from one to the other. So is a
        // cover still holding the old view before its jump.
        let gliding = self
            .run
            .as_ref()
            .is_some_and(|r| matches!(r.style, TransitionStyle::Glide | TransitionStyle::Move) || !r.cut);
        if let Some(raw) = target
            && let Some(sec) = self.section.clone()
            && !gliding
        {
            let shape = self.section_shape(&sec);
            self.pos = crate::camera_rooms::section_aim(&shape, raw, self.pos, self.view_half, false).0;
        }
        // 3. Limits, on the followed position — so the state itself never leaves
        // the level and there is nothing to un-clamp when the target comes back.
        // They bound what is SHOWN: the centre stays half a view inside each
        // edge. Clamping the centre to them instead showed half a screen of
        // nothing past every end of the level, which is the one thing limits
        // are for.
        if self.limits_on {
            for i in 0..2 {
                let half = self.view_half[i].max(0.0);
                let (lo, hi) = (self.limit_min[i] as f64 + half, self.limit_max[i] as f64 - half);
                // A limit that is not a number is ignored rather than applied.
                // `NaN <= hi` is false, so without this the "backwards
                // rectangle" branch below computes `(NaN + hi) * 0.5` and the
                // camera is NaN for the rest of the session.
                if !lo.is_finite() || !hi.is_finite() {
                    continue;
                }
                // A backwards rectangle is a typo, not a reason to snap the
                // camera to a corner: take the middle and stay put.
                self.pos[i] = if lo <= hi { self.pos[i].clamp(lo, hi) } else { (lo + hi) * 0.5 };
            }
        }
        // 4. Shake, added to what is drawn and never written back into `pos`.
        let mut out = self.pos;
        if self.shaking() {
            let left = (self.shake_left / self.shake_total.max(1e-6)).clamp(0.0, 1.0) as f64;
            let amp = self.shake_amp as f64 * left;
            let phase = t * SHAKE_HZ * std::f64::consts::TAU;
            out += DVec2::new(
                amp * phase.sin(),
                // A different rate on Y, so the motion is a jitter rather than a
                // line through the corners.
                amp * (phase * 1.37 + 1.7).sin(),
            );
            self.shake_left = (self.shake_left - dt.max(0.0)).max(0.0);
            if self.shake_left <= 0.0 {
                self.shake_amp = 0.0;
            }
        }
        // 5. Pixel snap, last — so it is the drawn position that lands on the
        // grid, shake included. Snapping before the shake would put the camera
        // on a whole pixel and then move it off one again, which is the entire
        // problem.
        //
        // Following, the camera is snapped to a whole number of pixels from
        // its target rather than to the world's grid: the target is drawn
        // where it really is, and rounding the camera on its own moved it a
        // pixel against the target on some frames and not others, so a player
        // walking steadily wobbled on screen. Held by a limit, there is
        // nothing to wobble against, and the world grid keeps the level still.
        if self.pixel_snap.is_finite() && self.pixel_snap > 0.0 {
            let ppu = self.pixel_snap as f64;
            let snap = |v: DVec2| DVec2::new((v.x * ppu).round() / ppu, (v.y * ppu).round() / ppu);
            let held = (self.pos - before_limits).length_squared() > 1e-18;
            out = match (target, held) {
                (Some(t), false) => t + snap(out - t),
                _ => snap(out),
            };
        }
        // Whatever those two added is what the transform will carry, and what
        // the next frame has to take back off before it reads a position.
        self.last_shake = out - self.pos;
        self.last_out = Some(out);
        out
    }
}

/// Step every 2D camera in the world one frame.
///
/// Runs **after** scripts, animation and physics — a follow camera has to read
/// where its target ended up this frame, not where it started. Play only: an
/// authoring session's camera is a thing you placed, and moving it because a
/// node moved would be the editor editing your scene.
pub fn step_all(world: &mut crate::ecs::World, dt: f32, t: f64) {
    step_all_view(world, dt, t, None);
}

/// [`step_all`], knowing the viewport's width over height, so the limits can
/// keep the whole view inside them. `None` clamps the centre alone.
pub fn step_all_view(world: &mut crate::ecs::World, dt: f32, t: f64, aspect: Option<f32>) {
    step_all_screen(world, dt, t, aspect, None);
}

/// The camera height in `art_pixels` world units per art pixel that puts a
/// whole number of the picture's `screen_px` rows on each art pixel, nearest
/// to `asked`; and that whole number.
pub fn pixel_perfect_height(asked: f32, screen_px: f32, art_pixels: f32) -> (f32, f32) {
    let per = screen_px / (asked.max(1e-3) * art_pixels.max(1e-3));
    let k = per.round().max(1.0);
    (screen_px / (k * art_pixels), k)
}

/// [`pixel_perfect_height`], never taller than `asked`.
pub fn pixel_perfect_height_within(asked: f32, screen_px: f32, art_pixels: f32) -> (f32, f32) {
    let per = screen_px / (asked.max(1e-3) * art_pixels.max(1e-3));
    let k = per.ceil().max(1.0);
    (screen_px / (k * art_pixels), k)
}

/// [`step_all_view`], also knowing how many pixels tall the picture is
/// (`screen_px`: the retro height, or the window's), which pixel-perfect
/// zoom (`Camera2D::art_pixels`) needs.
pub fn step_all_screen(world: &mut crate::ecs::World, dt: f32, t: f64, aspect: Option<f32>, screen_px: Option<f32>) {
    if let Some(px) = screen_px.filter(|p| *p > 0.0) {
        let cams: Vec<crate::ecs::Entity> = world.query::<Camera2D>().map(|(e, _)| e).collect();
        for e in cams {
            let Some(Some(cur)) = world.get::<crate::matter::Matter>(e).map(|m| match m {
                crate::matter::Matter::Camera { ortho: true, ortho_height, .. } => Some(*ortho_height),
                _ => None,
            }) else {
                continue;
            };
            let Some(c) = world.get_mut::<Camera2D>(e) else { continue };
            // A height that is not the one written last frame was written by
            // somebody else (a script zooming, the Inspector): it is the new ask.
            if c.zoom_written != Some(cur) {
                c.zoom_asked = Some(cur);
            }
            let write = if c.art_pixels > 0.0 {
                let asked = c.zoom_asked.unwrap_or(cur);
                let fit = c.zoom_fit as f32;
                // Auto-zoom closing in rounds to the next whole scale IN, so
                // the view still fits where it was zoomed to fit.
                let (h, k) = if fit < 1.0 {
                    pixel_perfect_height_within(asked * fit, px, c.art_pixels)
                } else {
                    pixel_perfect_height(asked, px, c.art_pixels)
                };
                c.pixel_snap = k * c.art_pixels;
                Some(h)
            } else {
                // Switched off: hand back the height that was asked for.
                c.zoom_asked.take().filter(|a| *a != cur)
            };
            c.zoom_written = write.or(Some(cur));
            if let Some(h) = write
                && let Some(crate::matter::Matter::Camera { ortho_height, .. }) = world.get_mut::<crate::matter::Matter>(e)
            {
                *ortho_height = h;
            }
        }
    }
    // Collected first: resolving a target's world transform reads the world,
    // and the write below needs it mutably.
    //
    // **Only an orthographic camera.** This function owns the transform of
    // everything it steps — it writes a position every frame — so stepping a
    // node that is not a 2D camera pins that node in place for the rest of the
    // session, and a script setting its position is silently stomped after the
    // scripts have run. Anything else carrying the component is inert, which is
    // also what makes the Inspector's "this does nothing until you switch the
    // projection back" true rather than aspirational.
    let jobs: Vec<(crate::ecs::Entity, String)> = world
        .query::<Camera2D>()
        .filter(|(e, _)| is_ortho_camera(world, *e) && !crate::matter::is_disabled(world, *e))
        .map(|(e, c)| (e, c.follow.clone()))
        .collect();
    // **Every followed name resolved once, not once per camera.** The lookup was
    // a scan of every `Name` in the world per camera per frame, which is fine
    // for the one camera a 2D game usually has and is quadratic in the case
    // somebody eventually builds — split screen, a minimap, a set of render
    // targets. Built only when something is actually being followed, so a scene
    // whose cameras are all placed by hand pays nothing.
    //
    // **A duplicate name resolves to the lowest entity index**, which is stable
    // for a scene loaded from a file (entities are allocated in document order)
    // and is at least always the same answer within a session. Two nodes sharing
    // a name is still ambiguous by construction — this makes the ambiguity
    // deterministic rather than dependent on how the world happened to be walked.
    let mut by_name: std::collections::HashMap<String, crate::ecs::Entity> =
        std::collections::HashMap::new();
    if jobs.iter().any(|(_, f)| !f.is_empty()) {
        for (te, n) in world.query::<crate::matter::Name>() {
            // A switched-off node is not somewhere to take the camera: it draws
            // nothing and its scripts do not run, so chasing it looks like the
            // camera wandering off on its own.
            if crate::matter::is_disabled(world, te) {
                continue;
            }
            match by_name.get_mut(&n.0) {
                Some(prev) if te.index() < prev.index() => *prev = te,
                Some(_) => {}
                None => {
                    by_name.insert(n.0.clone(), te);
                }
            }
        }
    }
    // Rooms, by tag, only when some camera keeps to them. A room on a node
    // ([`CameraRoom`]) counts for a camera with no tag as well, so a game with
    // no tilemap needs nothing but the rooms.
    let any_rect = world.query::<CameraRoom>().next().is_some();
    let tags: Vec<String> = world
        .query::<Camera2D>()
        .filter(|(_, c)| !c.room_tag.is_empty() || any_rect)
        .map(|(_, c)| c.room_tag.clone())
        .collect();
    let rooms: std::collections::HashMap<String, Vec<Room>> = tags.into_iter().map(|t| {
        let r = rooms_for(world, &t);
        (t, r)
    }).collect();
    for (e, follow) in jobs {
        // The camera's own place, and the frame its `translation` is written in.
        // A camera under a parent is unusual and legal; doing the arithmetic in
        // world space and converting back is what makes it work rather than
        // drifting by the parent's transform.
        let cam_world = crate::matter::world_transform(world, e);
        // An empty follow is "follow nothing", and must not be able to match a
        // node that happens to have an empty name — which the map would
        // otherwise hand back quite happily.
        let target = (!follow.is_empty())
            .then(|| by_name.get(follow.as_str()))
            .flatten()
            .map(|te| crate::matter::world_transform(world, *te).translation);
        let parent_world = world
            .get::<crate::matter::Parent>(e)
            .map(|p| p.0)
            .map(|p| crate::matter::world_transform(world, p))
            .unwrap_or(crate::transform::Transform::IDENTITY);
        let half = match (aspect, world.get::<crate::matter::Matter>(e)) {
            (Some(a), Some(crate::matter::Matter::Camera { ortho_height, .. })) if a.is_finite() && a > 0.0 => {
                let hh = (*ortho_height as f64 * 0.5).max(0.0);
                // Scaled with the camera's own scale, as the projection is.
                DVec2::new(hh * a as f64, hh)
            }
            _ => DVec2::ZERO,
        };
        let Some(c) = world.get_mut::<Camera2D>(e) else { continue };
        c.view_half = half;
        c.rooms = rooms.get(&c.room_tag).cloned().unwrap_or_default();
        let here = DVec2::new(cam_world.translation.x, cam_world.translation.y);
        let want = c.step(here, target.map(|p| DVec2::new(p.x, p.y)), dt, t);
        // Z is left exactly where it was: a 2D camera's depth is a decision
        // about the ortho range, not something a follow gets to touch.
        let world_pos =
            crate::math::DVec3::new(want.x, want.y, cam_world.translation.z);
        let mut w = cam_world;
        w.translation = world_pos;
        let local = parent_world.inv_mul(&w);
        if let Some(tr) = world.get_mut::<crate::transform::Transform>(e) {
            tr.translation = local.translation;
        }
        apply_auto_zoom(world, e);
    }
}

/// Write the auto-zoom into the camera's height: the authored height times
/// [`Camera2D::zoom_fit`]. A height that is not the one written last was put
/// there by somebody else (the Inspector, a script zooming) and becomes the new
/// authored one. Once auto-zoom is off and the zoom is back to 1, the authored
/// height is handed back and nothing is written again.
///
/// Pixel-perfect cameras take the zoom through their own rounding instead.
fn apply_auto_zoom(world: &mut crate::ecs::World, e: crate::ecs::Entity) {
    let Some(crate::matter::Matter::Camera { ortho_height, .. }) = world.get::<crate::matter::Matter>(e) else { return };
    let cur = *ortho_height;
    let Some(c) = world.get_mut::<Camera2D>(e) else { return };
    if c.art_pixels > 0.0 || !(c.auto_zoom || c.zoom_base.is_some()) {
        return;
    }
    if c.zoom_fit_written != Some(cur) {
        c.zoom_base = Some(cur);
    }
    let base = c.zoom_base.unwrap_or(cur);
    let h = if !c.auto_zoom && c.zoom_fit >= 1.0 {
        c.zoom_base = None;
        c.zoom_fit_written = None;
        c.zoom_fit = 1.0;
        base
    } else {
        let h = (base as f64 * c.zoom_fit) as f32;
        c.zoom_fit_written = Some(h);
        h
    };
    if h != cur
        && let Some(crate::matter::Matter::Camera { ortho_height, .. }) = world.get_mut::<crate::matter::Matter>(e)
    {
        *ortho_height = h;
    }
}

/// The world rectangle of every node tagged `tag`: the tile layers it is, or
/// holds anywhere beneath it, together.
pub fn rooms_tagged(world: &crate::ecs::World, tag: &str) -> Vec<[f64; 4]> {
    rooms_for(world, tag).into_iter().map(|r| r.rect).collect()
}

/// Every room a camera with room tag `tag` keeps to:
///
/// - each node tagged `tag`, as the area of the tile layers it is or holds;
/// - each node with a [`CameraRoom`] — tagged `tag`, or any when `tag` is
///   empty — as its rectangle, or as its tile layers when the rectangle has no
///   size.
///
/// In node order, each with the section its `CameraRoom` names.
pub fn rooms_for(world: &crate::ecs::World, tag: &str) -> Vec<Room> {
    let tagged = |n: crate::ecs::Entity| {
        !tag.is_empty() && world.get::<crate::matter::Tags>(n).is_some_and(|t| t.0.iter().any(|x| x == tag))
    };
    // Is `n` a room made of tile layers, and of which section?
    let tile_room = |n: crate::ecs::Entity| -> Option<String> {
        match world.get::<CameraRoom>(n) {
            Some(cr) if cr.from_tiles() && (tag.is_empty() || tagged(n)) => Some(cr.section.clone()),
            Some(_) => None,
            None => tagged(n).then(String::new),
        }
    };
    let mut out: std::collections::BTreeMap<u32, Room> = std::collections::BTreeMap::new();
    for (e, m) in world.query::<crate::matter::Matter>() {
        let crate::matter::Matter::Tilemap { cols, rows, tile, .. } = m else { continue };
        // The room node this layer belongs to: itself, or its nearest
        // ancestor that is one.
        let mut at = Some(e);
        let mut room = None;
        let mut guard = 0;
        while let Some(n) = at {
            if let Some(sec) = tile_room(n) {
                room = Some((n, sec));
                break;
            }
            at = world.get::<crate::matter::Parent>(n).map(|p| p.0);
            guard += 1;
            if guard > 256 {
                break;
            }
        }
        let Some((room, section)) = room else { continue };
        let r = world_rect(world, e, *cols as f64 * *tile as f64 * 0.5, *rows as f64 * *tile as f64 * 0.5);
        let e = out.entry(room.index()).or_insert(Room { rect: r, section });
        let o = &mut e.rect;
        *o = [o[0].min(r[0]), o[1].min(r[1]), o[2].max(r[2]), o[3].max(r[3])];
    }
    for (e, cr) in world.query::<CameraRoom>() {
        if cr.from_tiles() || crate::matter::is_disabled(world, e) || !(tag.is_empty() || tagged(e)) {
            continue;
        }
        let r = world_rect(world, e, cr.size[0] as f64 * 0.5, cr.size[1] as f64 * 0.5);
        out.insert(e.index(), Room { rect: r, section: cr.section.clone() });
    }
    out.into_values().collect()
}

/// The world-space bounds of a `2hw` by `2hh` rectangle centred on node `e`.
fn world_rect(world: &crate::ecs::World, e: crate::ecs::Entity, hw: f64, hh: f64) -> [f64; 4] {
    let xf = crate::matter::world_transform(world, e);
    let mut r = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let local = crate::math::Vec3::new((sx * hw) as f32, (sy * hh) as f32, 0.0);
        let p = xf.translation + (xf.rotation * (xf.scale * local)).as_dvec3();
        r = [r[0].min(p.x), r[1].min(p.y), r[2].max(p.x), r[3].max(p.y)];
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Running right, the camera settles ahead of the player; stopping keeps
    /// the lead, and running left swings it to the other side.
    #[test]
    fn the_camera_looks_ahead_of_where_the_target_is_going() {
        let mut c = Camera2D { smoothing: 0.0, look_ahead: [3.0, 0.0], ..Default::default() };
        c.step(at(0.0, 0.0), None, 0.016, 0.0);
        let mut x = 0.0;
        for _ in 0..240 {
            x += 0.1;
            c.step(at(0.0, 0.0), Some(at(x, 0.0)), 1.0 / 60.0, 0.0);
        }
        assert!((c.pos.x - (x + 3.0)).abs() < 0.05, "ahead by 3: {} vs {}", c.pos.x, x);
        for _ in 0..60 {
            c.step(at(0.0, 0.0), Some(at(x, 0.0)), 1.0 / 60.0, 0.0);
        }
        assert!((c.pos.x - (x + 3.0)).abs() < 0.05, "standing still keeps the lead");
        for _ in 0..240 {
            x -= 0.1;
            c.step(at(0.0, 0.0), Some(at(x, 0.0)), 1.0 / 60.0, 0.0);
        }
        assert!((c.pos.x - (x - 3.0)).abs() < 0.05, "running left leads left");
    }

    /// A room is the area of the tile layers under the tagged node, wherever
    /// they sit beneath it; untagged layers are not rooms.
    #[test]
    fn a_tagged_node_is_a_room_the_size_of_its_tile_layers() {
        use crate::matter::{Matter, Parent, Tags};
        use crate::transform::Transform;
        let mut w = crate::ecs::World::default();
        let level = w.spawn();
        w.insert(level, Transform { translation: crate::math::DVec3::new(10.0, 0.0, 0.0), ..Transform::IDENTITY });
        w.insert(level, Tags(vec!["room".into()]));
        let layer = w.spawn();
        w.insert(layer, Transform { translation: crate::math::DVec3::new(4.0, -2.0, 0.0), ..Transform::IDENTITY });
        w.insert(layer, Matter::Tilemap { cols: 8, rows: 4, tile: 1.0, data: vec![], tileset: String::new() });
        w.insert(layer, Parent(level));
        let stray = w.spawn();
        w.insert(stray, Transform::IDENTITY);
        w.insert(stray, Matter::Tilemap { cols: 2, rows: 2, tile: 1.0, data: vec![], tileset: String::new() });
        assert_eq!(rooms_tagged(&w, "room"), vec![[10.0, -4.0, 18.0, 0.0]]);
        assert!(rooms_tagged(&w, "other").is_empty());
    }

    /// In a room the view stays inside it; crossing into the next room glides
    /// the camera over rather than cutting.
    #[test]
    fn the_camera_keeps_to_the_room_the_target_is_in() {
        let mut c = Camera2D { smoothing: 0.2, ..Default::default() };
        c.view_half = DVec2::new(4.0, 2.0);
        c.rooms = vec![Room::plain([0.0, 0.0, 20.0, 10.0]), Room::plain([20.0, 0.0, 40.0, 10.0])];
        c.step(at(10.0, 5.0), None, 0.016, 0.0);
        for _ in 0..120 {
            c.step(at(10.0, 5.0), Some(at(19.0, 5.0)), 1.0 / 60.0, 0.0);
        }
        assert!((c.pos.x - 16.0).abs() < 0.01, "the view's right edge stops at the room's: {}", c.pos.x);
        c.step(at(10.0, 5.0), Some(at(21.0, 5.0)), 1.0 / 60.0, 0.0);
        assert!(c.pos.x > 16.0 && c.pos.x < 24.0, "a glide, not a cut: {}", c.pos.x);
        for _ in 0..240 {
            c.step(at(10.0, 5.0), Some(at(21.0, 5.0)), 1.0 / 60.0, 0.0);
        }
        assert!((c.pos.x - 24.0).abs() < 0.01, "the view's left edge stops at the new room's: {}", c.pos.x);
    }

    fn at(x: f64, y: f64) -> DVec2 {
        DVec2::new(x, y)
    }

    /// The first step adopts where the camera already is, rather than snapping
    /// it to the origin — a camera placed in the editor must not jump on Play.
    #[test]
    fn the_first_frame_adopts_the_camera_where_it_stands() {
        let mut c = Camera2D { smoothing: 0.0, ..Default::default() };
        let out = c.step(at(10.0, -4.0), None, 1.0 / 60.0, 0.0);
        assert_eq!(out, at(10.0, -4.0));
        assert_eq!(c.pos, at(10.0, -4.0));
    }

    /// Inside the dead zone nothing moves; outside it, only the part that left.
    #[test]
    fn a_dead_zone_holds_the_camera_still_until_the_target_leaves_it() {
        let mut c = Camera2D { smoothing: 0.0, dead_zone: [2.0, 1.0], ..Default::default() };
        c.step(at(0.0, 0.0), None, 0.016, 0.0);
        // Well inside: not a pixel.
        c.step(at(0.0, 0.0), Some(at(1.9, 0.9)), 0.016, 0.0);
        assert_eq!(c.pos, at(0.0, 0.0), "a target inside the box must not move the camera");
        // Three units out on X: the camera moves the one unit that left the box.
        c.step(at(0.0, 0.0), Some(at(3.0, 0.0)), 0.016, 0.0);
        assert!((c.pos.x - 1.0).abs() < 1e-9, "moved {} instead of 1", c.pos.x);
        assert_eq!(c.pos.y, 0.0);
    }

    /// The lag must be the same at 30 fps and at 144 — the reason smoothing is
    /// exponential and not a fraction per frame.
    #[test]
    fn the_lag_does_not_depend_on_the_frame_rate() {
        let run = |dt: f32, steps: usize| {
            let mut c = Camera2D { smoothing: 0.2, ..Default::default() };
            c.step(at(0.0, 0.0), None, dt, 0.0);
            for _ in 0..steps {
                c.step(at(0.0, 0.0), Some(at(10.0, 0.0)), dt, 0.0);
            }
            c.pos.x
        };
        let slow = run(1.0 / 30.0, 30); // one second
        let fast = run(1.0 / 144.0, 144); // the same second
        assert!(
            (slow - fast).abs() < 0.02,
            "a second of catching up gave {slow} at 30fps and {fast} at 144fps"
        );
        // …and a second at tau = 0.2 really has nearly arrived.
        assert!(slow > 9.9, "{slow}");
    }

    /// Zero smoothing snaps, which is what a game with no camera lag wants and
    /// what a `0` in the Inspector has to mean.
    #[test]
    fn no_smoothing_means_no_smoothing() {
        let mut c = Camera2D { smoothing: 0.0, ..Default::default() };
        c.step(at(0.0, 0.0), None, 0.016, 0.0);
        c.step(at(0.0, 0.0), Some(at(7.0, -3.0)), 0.016, 0.0);
        assert_eq!(c.pos, at(7.0, -3.0));
    }

    /// The limits clamp the follow state, so a target that wanders far outside
    /// and comes back does not drag the camera through a stored position it
    /// never actually had.
    #[test]
    fn limits_clamp_the_state_and_not_just_the_picture() {
        let mut c = Camera2D {
            smoothing: 0.0,
            limits_on: true,
            limit_min: [-5.0, -5.0],
            limit_max: [5.0, 5.0],
            ..Default::default()
        };
        c.step(at(0.0, 0.0), None, 0.016, 0.0);
        c.step(at(0.0, 0.0), Some(at(100.0, 0.0)), 0.016, 0.0);
        assert_eq!(c.pos.x, 5.0, "the camera must not show outside the level");
        // Back inside, immediately — not after crawling home from x = 100.
        let out = c.step(at(0.0, 0.0), Some(at(1.0, 0.0)), 0.016, 0.0);
        assert_eq!(out.x, 1.0);
    }

    /// A backwards limit rectangle is a typo. It must not pin the camera into a
    /// corner, which reads as the camera being broken rather than the numbers.
    #[test]
    fn a_backwards_limit_rectangle_parks_in_the_middle() {
        let mut c = Camera2D {
            smoothing: 0.0,
            limits_on: true,
            limit_min: [10.0, 0.0],
            limit_max: [-10.0, 0.0],
            ..Default::default()
        };
        c.step(at(3.0, 0.0), None, 0.016, 0.0);
        assert_eq!(c.pos.x, 0.0);
    }

    /// Shake moves the picture and not the follow — the point of keeping `pos`.
    #[test]
    fn a_shake_never_feeds_back_into_the_follow() {
        let mut c = Camera2D { smoothing: 0.0, ..Default::default() };
        c.step(at(0.0, 0.0), None, 0.016, 0.0);
        c.shake(2.0, 1.0);
        let mut moved = false;
        let mut t = 0.0;
        for _ in 0..30 {
            let out = c.step(at(0.0, 0.0), Some(at(0.0, 0.0)), 1.0 / 60.0, t);
            t += 1.0 / 60.0;
            assert_eq!(c.pos, at(0.0, 0.0), "the shake leaked into the follow state");
            moved |= (out - c.pos).length() > 1e-6;
        }
        assert!(moved, "a shake that never moved the picture is not a shake");
    }

    /// It ends, and it ends by fading rather than by stopping mid-swing.
    #[test]
    fn a_shake_runs_down_and_stops() {
        let mut c = Camera2D { smoothing: 0.0, ..Default::default() };
        c.step(at(0.0, 0.0), None, 0.016, 0.0);
        c.shake(3.0, 0.5);
        let mut t = 0.0;
        let mut peak_early: f64 = 0.0;
        let mut peak_late: f64 = 0.0;
        for i in 0..60 {
            let out = c.step(at(0.0, 0.0), None, 1.0 / 60.0, t);
            t += 1.0 / 60.0;
            let d = (out - c.pos).length();
            if i < 10 {
                peak_early = peak_early.max(d);
            } else if (20..30).contains(&i) {
                peak_late = peak_late.max(d);
            }
        }
        assert!(peak_late < peak_early, "{peak_late} was not weaker than {peak_early}");
        assert!(!c.shaking(), "the shake outlived its seconds");
        let out = c.step(at(0.0, 0.0), None, 1.0 / 60.0, t);
        assert_eq!(out, c.pos, "a finished shake must leave the camera exactly on target");
    }

    /// Shaking every frame while something explodes must not compound.
    #[test]
    fn shaking_repeatedly_does_not_build_an_unbounded_shake() {
        let mut c = Camera2D::default();
        for _ in 0..100 {
            c.shake(1.0, 0.3);
        }
        assert_eq!(c.shake_amp, 1.0);
        assert!(c.shake_left <= 0.3 + 1e-6);
    }

    /// The same frame on two machines has to look the same — the shake is a
    /// function of the clock, never of a random number.
    #[test]
    fn the_shake_is_the_same_on_every_machine() {
        let run = || {
            let mut c = Camera2D { smoothing: 0.0, ..Default::default() };
            c.step(at(0.0, 0.0), None, 0.016, 0.0);
            c.shake(2.0, 1.0);
            c.step(at(0.0, 0.0), None, 1.0 / 60.0, 12.345)
        };
        assert_eq!(run(), run());
    }

    /// **A pixel-art camera must land on whole pixels.** A camera that stops
    /// between two of them resamples every sprite in the scene by a fraction of
    /// one, and the art shimmers along its edges while nothing is moving. Every
    /// 2D project writes this by hand against a constant the engine already
    /// knows.
    ///
    /// Snapping the drawn position and not the position it was given is the
    /// part that matters: round what the script wrote and a camera eased a
    /// third of a pixel a frame never moves at all. (A camera following a
    /// target snaps to whole pixels from the target instead; see
    /// `a_followed_target_does_not_wobble_on_screen`.)
    #[test]
    fn a_snapped_camera_draws_on_whole_pixels_and_still_creeps_between_them() {
        let mut c = Camera2D { smoothing: 0.0, pixel_snap: 32.0, ..Default::default() };
        let step = 1.0 / 32.0;
        let out = c.step(at(0.0, 0.0), None, 0.016, 0.0);
        assert_eq!(out.x, 0.0);
        // A script easing it a third of a pixel at a time.
        let out = c.step(at(step / 3.0, 0.0), None, 0.016, 0.0);
        assert_eq!(out.x, 0.0, "a third of a pixel should draw at the same pixel");
        c.step(at(step * 0.7, 0.0), None, 0.016, 0.0);
        let out = c.step(at(step * 1.1, 0.0), None, 0.016, 0.0);
        assert!((out.x - step).abs() < 1e-9, "the camera never crossed a pixel: {}", out.x);

        // Off is off.
        let mut plain = Camera2D { smoothing: 0.0, ..Default::default() };
        plain.step(at(0.0, 0.0), Some(at(0.0, 0.0)), 0.016, 0.0);
        let out = plain.step(at(0.0, 0.0), Some(at(step / 3.0, 0.0)), 0.016, 0.0);
        assert!((out.x - step / 3.0).abs() < 1e-9, "an unsnapped camera was rounded");
    }

    /// **Two nodes with the same name resolve to the same one every frame.**
    /// Following was a linear scan that took whichever `Name` the world yielded
    /// first, so a scene with a duplicate name — a prefab dropped in twice, a
    /// spawned copy — could hand the camera a different target from one frame to
    /// the next and the picture jumped between two places with nothing in the
    /// scene changing.
    ///
    /// It is still ambiguous by construction. The guarantee is that it is
    /// ambiguous the same way each time: the lowest entity index wins, which for
    /// a scene loaded from a file is the one written first.
    #[test]
    fn a_duplicated_follow_target_resolves_to_the_same_node_every_frame() {
        let mut world = crate::ecs::World::default();
        let named = |world: &mut crate::ecs::World, name: &str, x: f64| {
            let e = world.spawn();
            let mut t = crate::transform::Transform::default();
            t.translation.x = x;
            world.insert(e, t);
            world.insert(e, crate::matter::Name(name.to_string()));
            e
        };
        // Two "Player"s. The first one spawned is the one to follow.
        let _first = named(&mut world, "Player", 100.0);
        let _second = named(&mut world, "Player", -100.0);
        let cam = world.spawn();
        world.insert(cam, crate::transform::Transform::default());
        world.insert(
            cam,
            crate::matter::Matter::Camera {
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
                draws: crate::CameraDraws::default(),
                post_after: false,
                near: 0.05,
                far: 300_000.0,
            },
        );
        world.insert(cam, Camera2D { follow: "Player".into(), smoothing: 0.0, ..Default::default() });
        for _ in 0..4 {
            step_all(&mut world, 0.016, 0.0);
            let x = world.get::<crate::transform::Transform>(cam).unwrap().translation.x;
            assert_eq!(x, 100.0, "the camera followed the other Player");
        }
    }

    /// **An empty `follow` is "follow nothing", not "follow the node with no
    /// name".** Resolving the whole map up front made that a live possibility —
    /// an unnamed node is `Name("")` and the map would have handed it back.
    #[test]
    fn following_nothing_does_not_match_a_node_with_no_name() {
        let mut world = crate::ecs::World::default();
        let unnamed = world.spawn();
        let mut t = crate::transform::Transform::default();
        t.translation.x = -500.0;
        world.insert(unnamed, t);
        world.insert(unnamed, crate::matter::Name(String::new()));
        // A second camera that does follow something, so the name map is built
        // at all — the empty-name entry only exists once it is.
        let target = world.spawn();
        world.insert(target, crate::transform::Transform::default());
        world.insert(target, crate::matter::Name("Player".into()));

        let ortho = || crate::matter::Matter::Camera {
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
            draws: crate::CameraDraws::default(),
            post_after: false,
            near: 0.05,
            far: 300_000.0,
        };
        let follower = world.spawn();
        world.insert(follower, crate::transform::Transform::default());
        world.insert(follower, ortho());
        world.insert(follower, Camera2D { follow: "Player".into(), ..Default::default() });

        let idle = world.spawn();
        let mut t = crate::transform::Transform::default();
        t.translation.x = 9.0;
        world.insert(idle, t);
        world.insert(idle, ortho());
        world.insert(idle, Camera2D::default());

        step_all(&mut world, 0.016, 0.0);
        assert_eq!(
            world.get::<crate::transform::Transform>(idle).unwrap().translation.x,
            9.0,
            "a camera following nothing was taken to the node with no name"
        );
    }

    /// A camera that follows nothing is not moved by this at all — the position
    /// is somebody else's, and stepping it would be the engine editing a node
    /// a script or the editor owns.
    #[test]
    fn a_camera_following_nothing_is_left_where_it_is() {
        let mut world = crate::ecs::World::default();
        let cam = world.spawn();
        let mut t = crate::transform::Transform::default();
        t.translation.x = 7.0;
        world.insert(cam, t);
        world.insert(
            cam,
            crate::matter::Matter::Camera {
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
                draws: crate::CameraDraws::default(),
                post_after: false,
                near: 0.05,
                far: 300_000.0,
            },
        );
        world.insert(cam, Camera2D::default());
        step_all(&mut world, 0.016, 0.0);
        assert_eq!(world.get::<crate::transform::Transform>(cam).unwrap().translation.x, 7.0);
    }

    /// Limits keep what the camera SHOWS inside them. An 11-unit-tall view at
    /// 16:9 is ±9.78 wide, so a camera limited to a 60×16 level and chasing a
    /// target at its left end stops 9.78 in, not at the edge with half a
    /// screen of nothing beyond it.
    #[test]
    fn limits_keep_the_view_inside_the_level() {
        let mut c = Camera2D {
            limits_on: true,
            limit_min: [0.0, 0.0],
            limit_max: [60.0, 16.0],
            smoothing: 0.0,
            view_half: DVec2::new(5.5 * 16.0 / 9.0, 5.5),
            ..Default::default()
        };
        let out = c.step(DVec2::ZERO, Some(DVec2::new(1.0, 1.0)), 1.0 / 60.0, 0.0);
        assert!((out.x - 5.5 * 16.0 / 9.0).abs() < 1e-6 && (out.y - 5.5).abs() < 1e-6, "{out:?}");
        // A level narrower than the view: the camera sits in its middle.
        c.limit_max = [8.0, 16.0];
        let out = c.step(out, Some(DVec2::new(1.0, 1.0)), 1.0 / 60.0, 0.0);
        assert!((out.x - 4.0).abs() < 1e-6, "{out:?}");
    }

    /// A script moving a snapped camera itself, a third of a pixel a frame:
    /// what is drawn never steps backwards. Last frame's rounding used to be
    /// taken off each fresh position, a different fraction of a pixel every
    /// frame.
    #[test]
    fn a_script_driven_snapped_camera_moves_steadily() {
        let ppu = 8.0f64;
        let mut c = Camera2D { pixel_snap: ppu as f32, ..Default::default() };
        let mut script = DVec2::ZERO;
        let mut last = f64::MIN;
        for f in 0..200 {
            // The script keeps its own unrounded position and writes it.
            script.x += 0.3 / ppu;
            let out = c.step(script, None, 1.0 / 60.0, f as f64 / 60.0);
            assert!(out.x >= last, "frame {f}: drawn at {} after {last}", out.x * ppu);
            assert!((out.x - script.x).abs() <= 0.5 / ppu + 1e-9, "within half a pixel of where the script put it");
            last = out.x;
        }
    }

    /// Following a target that moves a steady 2.8 pixels a frame, the target's
    /// place on screen never reverses: the camera keeps a whole-pixel offset
    /// from it. Rounded on its own, the camera crossed pixel boundaries on
    /// different frames from the target and the target wobbled a pixel.
    #[test]
    fn a_followed_target_does_not_wobble_on_screen() {
        for fps in [60.0f64, 75.0, 120.0, 144.0, 165.0] {
            let ppu = 24.0f64;
            let mut c = Camera2D { pixel_snap: ppu as f32, smoothing: 0.15, ..Default::default() };
            let speed = 2.8 * 60.0 / ppu; // 2.8 px a frame at 60, the same speed at every rate
            let dt = 1.0 / fps;
            let mut here = DVec2::ZERO;
            let mut screen: Vec<f64> = Vec::new();
            for f in 0..(fps as usize * 4) {
                let target = DVec2::new(speed * f as f64 * dt, 0.0);
                here = c.step(here, Some(target), dt as f32, f as f64 * dt);
                // Where the target lands on screen, in pixels from the centre.
                screen.push(((target.x - here.x) * ppu).round());
            }
            let moves: Vec<f64> = screen.windows(2).map(|w| w[1] - w[0]).filter(|d| *d != 0.0).collect();
            let reversals = moves.windows(2).filter(|w| w[0].signum() != w[1].signum()).count();
            assert_eq!(reversals, 0, "at {fps} fps the target turned back on screen {reversals} times");
        }
    }

    /// Held still by a limit, a snapped camera sits on the world's pixel grid,
    /// so the level does not shimmer while the player walks into a wall.
    #[test]
    fn a_camera_held_by_a_limit_sits_on_the_grid() {
        let ppu = 8.0f64;
        let mut c = Camera2D {
            pixel_snap: ppu as f32,
            smoothing: 0.0,
            limits_on: true,
            limit_min: [-10.0, -10.0],
            limit_max: [5.03, 10.0],
            ..Default::default()
        };
        let mut here = DVec2::ZERO;
        for f in 0..30 {
            here = c.step(here, Some(DVec2::new(20.0 + f as f64 * 0.01, 0.0)), 1.0 / 60.0, f as f64 / 60.0);
        }
        assert!(((here.x * ppu) - (here.x * ppu).round()).abs() < 1e-9, "on the grid: {}", here.x * ppu);
    }

    /// `artPixels = 8` on a 240-row picture: a camera 11 units tall (2.73
    /// screen pixels an art pixel) is held at 10 (exactly 3), the snap is set
    /// to match, a script's zoom to 15 lands on 15 (exactly 2), and switching
    /// it off hands back the height that was asked for.
    #[test]
    fn art_pixels_hold_the_zoom_at_a_whole_scale() {
        use crate::ecs::World;
        use crate::matter::Matter;
        let mut world = World::default();
        let e = world.spawn();
        world.insert(e, crate::transform::Transform::IDENTITY);
        world.insert(e, Matter::Camera {
            fov_y: 1.0,
            active: true,
            target: String::new(),
            cull_mask: !0,
            target_w: 0,
            target_h: 0,
            target_hz: 0.0,
            ortho: true,
            ortho_height: 11.0,
            stack: Vec::new(),
            draws: crate::CameraDraws::default(),
            post_after: false,
            near: 0.05,
            far: 300_000.0,
        });
        world.insert(e, Camera2D { art_pixels: 8.0, ..Default::default() });
        let height = |w: &World| match w.get::<Matter>(e) {
            Some(Matter::Camera { ortho_height, .. }) => *ortho_height,
            _ => unreachable!(),
        };
        step_all_screen(&mut world, 1.0 / 60.0, 0.0, Some(16.0 / 9.0), Some(240.0));
        assert_eq!(height(&world), 10.0);
        assert_eq!(world.get::<Camera2D>(e).unwrap().pixel_snap, 24.0);
        // A script zooms out.
        if let Some(Matter::Camera { ortho_height, .. }) = world.get_mut::<Matter>(e) {
            *ortho_height = 15.0;
        }
        step_all_screen(&mut world, 1.0 / 60.0, 0.0, Some(16.0 / 9.0), Some(240.0));
        assert_eq!(height(&world), 15.0);
        step_all_screen(&mut world, 1.0 / 60.0, 0.0, Some(16.0 / 9.0), Some(240.0));
        assert_eq!(height(&world), 15.0, "and stays put");
        // Off: back to what was asked.
        if let Some(Matter::Camera { ortho_height, .. }) = world.get_mut::<Matter>(e) {
            *ortho_height = 11.0;
        }
        step_all_screen(&mut world, 1.0 / 60.0, 0.0, Some(16.0 / 9.0), Some(240.0));
        world.get_mut::<Camera2D>(e).unwrap().art_pixels = 0.0;
        step_all_screen(&mut world, 1.0 / 60.0, 0.0, Some(16.0 / 9.0), Some(240.0));
        assert_eq!(height(&world), 11.0);
    }

    // ---- sections, rect rooms and transitions ----

    fn ortho_cam(world: &mut crate::ecs::World, x: f64, y: f64, height: f32) -> crate::ecs::Entity {
        let cam = world.spawn();
        let mut t = crate::transform::Transform::default();
        t.translation.x = x;
        t.translation.y = y;
        world.insert(cam, t);
        world.insert(
            cam,
            crate::matter::Matter::Camera {
                fov_y: 1.0,
                active: true,
                target: String::new(),
                cull_mask: u32::MAX,
                target_w: 0,
                target_h: 0,
                target_hz: 0.0,
                ortho: true,
                ortho_height: height,
                stack: Vec::new(),
                draws: crate::CameraDraws::default(),
                post_after: false,
                near: 0.05,
                far: 300_000.0,
            },
        );
        cam
    }

    fn named(world: &mut crate::ecs::World, name: &str, x: f64, y: f64) -> crate::ecs::Entity {
        let e = world.spawn();
        let mut t = crate::transform::Transform::default();
        t.translation.x = x;
        t.translation.y = y;
        world.insert(e, t);
        world.insert(e, crate::matter::Name(name.into()));
        e
    }

    fn rect_room(world: &mut crate::ecs::World, cx: f64, cy: f64, w: f32, h: f32, section: &str) -> crate::ecs::Entity {
        let e = world.spawn();
        let mut t = crate::transform::Transform::default();
        t.translation.x = cx;
        t.translation.y = cy;
        world.insert(e, t);
        world.insert(e, CameraRoom { size: [w, h], section: section.into() });
        e
    }

    fn view_inside(rects: &[[f64; 4]], c: DVec2, half: DVec2) -> bool {
        let eps = 1e-6;
        (0..=10).all(|i| {
            (0..=10).all(|j| {
                let p = DVec2::new(c.x - half.x + 2.0 * half.x * i as f64 / 10.0, c.y - half.y + 2.0 * half.y * j as f64 / 10.0);
                rects.iter().any(|r| p.x >= r[0] - eps && p.x <= r[2] + eps && p.y >= r[1] - eps && p.y <= r[3] + eps)
            })
        })
    }

    /// The acceptance case end to end: two rect rooms on plain nodes, no
    /// tilemap anywhere, make one L-shaped section. A smoothed camera chasing a
    /// target along the floor and up the shaft never shows outside the L — not
    /// even crossing the corner, where a straight-line glide would cut across
    /// the empty quarter.
    #[test]
    fn a_rect_room_l_section_never_shows_outside_its_union() {
        let mut world = crate::ecs::World::default();
        // Floor 40×10 from (0,0); shaft 10×30 above its left end.
        rect_room(&mut world, 20.0, 5.0, 40.0, 10.0, "keep");
        rect_room(&mut world, 5.0, 25.0, 10.0, 30.0, "keep");
        let union = [[0.0, 0.0, 40.0, 10.0], [0.0, 10.0, 10.0, 40.0]];
        let player = named(&mut world, "P", 35.0, 2.0);
        let cam = ortho_cam(&mut world, 35.0, 5.0, 6.0);
        world.insert(cam, Camera2D { follow: "P".into(), smoothing: 0.3, ..Default::default() });
        let aspect = 8.0 / 6.0; // a view 8 wide and 6 tall
        let half = DVec2::new(4.0, 3.0);
        // The player walks left along the floor, then straight up the shaft —
        // fast, so the smoothed camera lags round the bend.
        let mut path = Vec::new();
        for i in 0..=60 {
            path.push(DVec2::new(35.0 - 30.0 * i as f64 / 60.0, 2.0));
        }
        for i in 0..=60 {
            path.push(DVec2::new(5.0, 2.0 + 36.0 * i as f64 / 60.0));
        }
        for _ in 0..120 {
            path.push(DVec2::new(5.0, 38.0));
        }
        for p in path {
            world.get_mut::<crate::transform::Transform>(player).unwrap().translation = crate::math::DVec3::new(p.x, p.y, 0.0);
            step_all_view(&mut world, 1.0 / 60.0, 0.0, Some(aspect));
            let t = world.get::<crate::transform::Transform>(cam).unwrap().translation;
            assert!(view_inside(&union, DVec2::new(t.x, t.y), half), "the view left the L at {t:?} chasing {p:?}");
        }
        let t = world.get::<crate::transform::Transform>(cam).unwrap().translation;
        assert!((t.x - 5.0).abs() < 0.01 && (t.y - 37.0).abs() < 0.05, "up the shaft, the camera went up it: {t:?}");
        assert_eq!(world.get::<Camera2D>(cam).unwrap().section.as_deref(), Some("keep"));
        assert!(world.get::<Camera2D>(cam).unwrap().run.is_none(), "one section: no transition ever played");
    }

    /// A room needs no tilemap: a rect room on a plain node is a room, with no
    /// tag on the camera, and its rectangle follows the node's scale.
    #[test]
    fn a_rect_room_node_works_with_no_tilemap() {
        let mut world = crate::ecs::World::default();
        let r = rect_room(&mut world, 10.0, 0.0, 20.0, 10.0, "");
        world.get_mut::<crate::transform::Transform>(r).unwrap().scale = crate::math::Vec3::new(2.0, 1.0, 1.0);
        assert_eq!(rooms_for(&world, ""), vec![Room::plain([-10.0, -5.0, 30.0, 5.0])]);
        // A camera with a room tag keeps to rooms carrying it only.
        assert!(rooms_for(&world, "level").is_empty());
        world.insert(r, crate::matter::Tags(vec!["level".into()]));
        assert_eq!(rooms_for(&world, "level").len(), 1);
        // And a zero-size room on a tagged tilemap node names its section.
        let tiles = world.spawn();
        world.insert(tiles, crate::transform::Transform::IDENTITY);
        world.insert(tiles, crate::matter::Matter::Tilemap { cols: 4, rows: 2, tile: 1.0, data: vec![], tileset: String::new() });
        world.insert(tiles, CameraRoom { size: [0.0, 0.0], section: "caves".into() });
        let got = rooms_for(&world, "");
        assert!(got.contains(&Room { rect: [-2.0, -1.0, 2.0, 1.0], section: "caves".into() }), "{got:?}");
        // End to end: the camera keeps its view inside the rect room.
        let mut world = crate::ecs::World::default();
        rect_room(&mut world, 10.0, 0.0, 20.0, 10.0, "");
        named(&mut world, "P", 19.0, 0.0);
        let cam = ortho_cam(&mut world, 10.0, 0.0, 6.0);
        world.insert(cam, Camera2D { follow: "P".into(), smoothing: 0.0, ..Default::default() });
        step_all_view(&mut world, 1.0 / 60.0, 0.0, Some(8.0 / 6.0));
        step_all_view(&mut world, 1.0 / 60.0, 0.0, Some(8.0 / 6.0));
        let x = world.get::<crate::transform::Transform>(cam).unwrap().translation.x;
        assert!((x - 16.0).abs() < 1e-5, "the view's right edge stops at the room's: {x}");
    }

    /// Two sections, A then B to its right. Walking across plays the camera's
    /// transition: by default a glide that eases over in its time, following
    /// the target as it goes.
    #[test]
    fn crossing_to_another_section_glides_by_default() {
        let mut c = Camera2D { smoothing: 0.0, view_half: DVec2::new(4.0, 3.0), ..Default::default() };
        c.rooms = vec![
            Room { rect: [0.0, 0.0, 20.0, 10.0], section: "a".into() },
            Room { rect: [20.0, 0.0, 40.0, 10.0], section: "b".into() },
        ];
        c.step(at(16.0, 5.0), Some(at(19.0, 5.0)), 1.0 / 60.0, 0.0);
        assert_eq!(c.pos.x, 16.0);
        c.step(at(16.0, 5.0), Some(at(21.0, 5.0)), 1.0 / 60.0, 0.0);
        let run = c.run.clone().expect("crossing plays a transition");
        assert_eq!(run.style, TransitionStyle::Glide);
        assert!(c.pos.x > 16.0 && c.pos.x < 17.0, "a glide starts slowly: {}", c.pos.x);
        // Half way through its half second it is half way across.
        for _ in 0..14 {
            c.step(at(0.0, 0.0), Some(at(21.0, 5.0)), 1.0 / 60.0, 0.0);
        }
        assert!((c.pos.x - 20.0).abs() < 0.3, "half way at half time: {}", c.pos.x);
        for _ in 0..20 {
            c.step(at(0.0, 0.0), Some(at(21.0, 5.0)), 1.0 / 60.0, 0.0);
        }
        assert!(c.run.is_none(), "over after its time");
        assert_eq!(c.pos.x, 24.0, "in B, the view's left edge on B's");
    }

    /// A rule for the pair: a cover fills the screen while the old view holds
    /// still, the camera jumps while covered, and the colour clears.
    #[test]
    fn a_cover_between_two_sections_jumps_while_the_screen_is_covered() {
        let mut c = Camera2D { smoothing: 0.0, view_half: DVec2::new(4.0, 3.0), ..Default::default() };
        c.transition_rules.push(TransitionRule { a: "a".into(), b: "b".into(), style: TransitionStyle::Cover, seconds: 0.4 });
        c.rooms = vec![
            Room { rect: [0.0, 0.0, 20.0, 10.0], section: "a".into() },
            Room { rect: [20.0, 0.0, 40.0, 10.0], section: "b".into() },
        ];
        c.step(at(16.0, 5.0), Some(at(19.0, 5.0)), 0.1, 0.0);
        assert!(c.cover().is_none());
        c.step(at(16.0, 5.0), Some(at(21.0, 5.0)), 0.1, 0.0);
        assert_eq!(c.pos.x, 16.0, "the old view holds while the screen fills");
        let a = c.cover().expect("covering")[3];
        assert!((a - 0.5).abs() < 1e-6, "half filled after half the fill: {a}");
        c.step(at(0.0, 0.0), Some(at(21.0, 5.0)), 0.1, 0.0);
        assert_eq!(c.pos.x, 16.0);
        assert_eq!(c.cover().unwrap()[3], 1.0, "fully covered");
        c.step(at(0.0, 0.0), Some(at(21.0, 5.0)), 0.1, 0.0);
        assert_eq!(c.pos.x, 24.0, "the jump, under the cover");
        c.step(at(0.0, 0.0), Some(at(21.0, 5.0)), 0.1, 0.0);
        assert!((c.cover().unwrap()[3] - 0.5).abs() < 1e-6, "clearing");
        c.step(at(0.0, 0.0), Some(at(21.0, 5.0)), 0.1, 0.0);
        assert!(c.cover().is_none() && c.run.is_none(), "cleared and over");
        // Back the other way the same rule applies.
        c.step(at(0.0, 0.0), Some(at(19.0, 5.0)), 0.1, 0.0);
        assert_eq!(c.run.as_ref().map(|r| r.style), Some(TransitionStyle::Cover));
    }

    /// A door's transition from a script: the callback is handed over at full
    /// cover, the camera holds for the frame that runs it, and only then jumps
    /// to wherever the callback put the target.
    #[test]
    fn a_door_runs_its_callback_under_the_cover() {
        let mut c = Camera2D { smoothing: 0.0, view_half: DVec2::new(4.0, 3.0), ..Default::default() };
        c.step(at(0.0, 0.0), Some(at(0.0, 0.0)), 0.1, 0.0);
        c.begin_transition(TransitionStyle::Cover, Some(0.2), Some([1.0, 1.0, 1.0, 1.0]), Some(7));
        c.step(at(0.0, 0.0), Some(at(0.0, 0.0)), 0.1, 0.0);
        assert!(c.due.is_empty(), "not yet: the screen is still filling");
        c.step(at(0.0, 0.0), Some(at(0.0, 0.0)), 0.1, 0.0);
        assert_eq!(c.due, vec![7], "covered: the door's function runs now");
        assert_eq!(c.cover().unwrap(), [1.0, 1.0, 1.0, 1.0], "in the colour the script asked for");
        c.due.clear();
        // The callback moved the player to (50, 0).
        c.step(at(0.0, 0.0), Some(at(50.0, 0.0)), 0.1, 0.0);
        assert_eq!(c.pos.x, 50.0, "jumped to the player after the callback");
        assert!(c.transitioning());
        c.step(at(0.0, 0.0), Some(at(50.0, 0.0)), 0.1, 0.0);
        assert!(!c.transitioning());
        // A glide door runs its callback first and glides from the old view.
        c.begin_transition(TransitionStyle::Glide, Some(0.2), None, Some(8));
        c.step(at(0.0, 0.0), Some(at(50.0, 0.0)), 0.1, 0.0);
        assert_eq!((c.due.clone(), c.pos.x), (vec![8], 50.0), "callback first, camera held");
        c.step(at(0.0, 0.0), Some(at(70.0, 0.0)), 0.1, 0.0);
        assert!(c.pos.x > 50.0 && c.pos.x < 70.0, "gliding: {}", c.pos.x);
        // Replacing a transition before its callback ran still runs it.
        c.due.clear();
        c.begin_transition(TransitionStyle::Cover, Some(1.0), None, Some(9));
        c.begin_transition(TransitionStyle::Cut, None, None, None);
        assert_eq!(c.due, vec![9]);
    }

    /// Auto-zoom, through the height: a view wider than a shaft closes in to
    /// fit it, and hands the authored height back once the target is out.
    #[test]
    fn auto_zoom_closes_in_to_fit_and_gives_the_height_back() {
        let mut world = crate::ecs::World::default();
        rect_room(&mut world, 20.0, 5.0, 40.0, 10.0, "keep");
        rect_room(&mut world, 5.0, 25.0, 10.0, 30.0, "keep");
        let player = named(&mut world, "P", 30.0, 5.0);
        let cam = ortho_cam(&mut world, 30.0, 5.0, 9.0);
        world.insert(cam, Camera2D { follow: "P".into(), smoothing: 0.0, auto_zoom: true, ..Default::default() });
        let height = |w: &crate::ecs::World| match w.get::<crate::matter::Matter>(cam) {
            Some(crate::matter::Matter::Camera { ortho_height, .. }) => *ortho_height,
            _ => unreachable!(),
        };
        let aspect = 16.0 / 9.0; // 16 wide: too wide for the 10-wide shaft
        step_all_view(&mut world, 1.0 / 60.0, 0.0, Some(aspect));
        assert_eq!(height(&world), 9.0, "on the floor the view fits");
        world.get_mut::<crate::transform::Transform>(player).unwrap().translation = crate::math::DVec3::new(5.0, 30.0, 0.0);
        for _ in 0..3 {
            step_all_view(&mut world, 1.0 / 60.0, 0.0, Some(aspect));
        }
        assert!((height(&world) - 9.0 * 10.0 / 16.0).abs() < 1e-4, "closed in to the shaft's width: {}", height(&world));
        world.get_mut::<crate::transform::Transform>(player).unwrap().translation = crate::math::DVec3::new(30.0, 5.0, 0.0);
        for _ in 0..3 {
            step_all_view(&mut world, 1.0 / 60.0, 0.0, Some(aspect));
        }
        assert_eq!(height(&world), 9.0, "never past the authored height");
    }
}
