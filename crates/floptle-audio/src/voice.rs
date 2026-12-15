//! Playing voices + the render core.
//!
//! [`AudioCore`] is the whole audible state of the game — voices, mixer,
//! listener — with a pure `render` function. The cpal backend owns one on the
//! audio thread; tests drive one directly. Nothing here touches a device.

use glam::DVec3;

use crate::clip::ClipRef;
use crate::clip_stream::{ClipStream, Read, StreamReader};
use crate::mixer::{MixerDesc, MixerDsp};
use crate::source::{EndBehavior, PlayParams, SpatialMode};
use crate::spatial::{pan_gains, spatialize, Listener};
use crate::stream::{StreamRef, STREAM_RATE};

/// Handle to a playing (or finished) sound. Never reused.
pub type VoiceId = u64;

/// Hard cap on simultaneous voices; new sounds beyond it are dropped (the
/// mix is mush long before this anyway).
pub const MAX_VOICES: usize = 256;

/// How many voice groups a play session can name. The list is allocated
/// once, up front, so naming a group never grows it on the audio thread; a
/// group past this many plays ungrouped.
pub const MAX_GROUPS: usize = 64;

/// Per-voice gain smoothing (declick) — fast enough to feel instant.
const VOICE_SMOOTH_MS: f32 = 4.0;

/// Where a voice's samples come from.
///
/// A stream is not a special kind of playback bolted on beside the mixer — it
/// is a different *source* for the same voice, so a remote player's microphone
/// gets spatialisation, distance falloff, mixer routing and effects for free.
/// That is the whole reason `voice.source(peer)` can be handed to code that
/// only knows about `audio.play`: it really is the same thing.
enum Source {
    Clip(ClipRef),
    /// A live stream, plus the one-sample interpolation window the resampler
    /// needs (`prev`/`next` bracket the fractional read position).
    Stream { ring: StreamRef, prev: f32, next: f32 },
    /// A clip decoded as it plays ([`crate::clip_stream`]). Its playhead
    /// counts frames from the start of the file and keeps counting through
    /// each loop, so its place within a pass is the playhead modulo the
    /// pass.
    Streamed(StreamReader),
}

impl Source {
    /// The source's native rate, for the resampling step.
    fn sample_rate(&self) -> u32 {
        match self {
            Self::Clip(c) => c.sample_rate,
            Self::Stream { .. } => STREAM_RATE,
            Self::Streamed(r) => r.sample_rate(),
        }
    }

    /// Where the playhead `pos` is in the sound, in seconds; 0 for a live
    /// stream, which is not partway through anything.
    fn position_secs(&self, pos: f64) -> f32 {
        match self {
            Self::Clip(c) if c.sample_rate > 0 => (pos / c.sample_rate as f64) as f32,
            Self::Streamed(r) if r.sample_rate() > 0 => {
                let at = match r.pass_frames() {
                    Some(pass) => pos % pass as f64,
                    None => pos,
                };
                (at / r.sample_rate() as f64) as f32
            }
            _ => 0.0,
        }
    }
}

/// The shape of a fade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FadeCurve {
    /// Rises on a quarter sine and falls on a quarter cosine, so a sound
    /// fading out under one fading in keeps the loudness steady (their
    /// powers sum to one). What music wants, and the default.
    #[default]
    EqualPower,
    /// A straight line in amplitude. Two copies of the *same* sound
    /// crossfaded this way sum to exactly the original.
    Linear,
}

impl FadeCurve {
    /// Every spelling [`Self::parse`] accepts.
    pub const ACCEPTS: &'static [&'static str] = &["equalPower", "linear"];

    /// The user-facing spelling; case-insensitive.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "equalpower" => Some(Self::EqualPower),
            "linear" => Some(Self::Linear),
            _ => None,
        }
    }
}

/// A fade in progress on one voice: a gain on top of its volume, gliding from
/// `from` to `to` over a time the audio thread counts in samples. It runs on
/// the mix's own clock, so a game paused (or slowed) by its time scale keeps
/// fading its music; a voice that is itself paused holds its fade.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fade {
    from: f32,
    to: f32,
    /// 0..1 through the fade; 1 = done, holding `to`.
    t: f32,
    /// How much `t` moves per output sample.
    step: f32,
    curve: FadeCurve,
    /// End the voice once the fade is done.
    stop: bool,
}

impl Fade {
    /// No fade: a steady gain of 1.
    pub const NONE: Self = Self { from: 1.0, to: 1.0, t: 1.0, step: 0.0, curve: FadeCurve::EqualPower, stop: false };

    /// A fade from `from` to `to` over `secs` at `sample_rate`; `stop` ends
    /// the voice when it is done. A fade of no length is a jump.
    pub fn new(from: f32, to: f32, secs: f32, sample_rate: f32, curve: FadeCurve, stop: bool) -> Self {
        let samples = secs.max(0.0) * sample_rate;
        let (t, step) = if samples >= 1.0 { (0.0, 1.0 / samples) } else { (1.0, 0.0) };
        Self { from: from.clamp(0.0, 4.0), to: to.clamp(0.0, 4.0), t, step, curve, stop }
    }

    /// The gain it is at.
    pub fn gain(&self) -> f32 {
        let t = self.t.clamp(0.0, 1.0);
        let (a, b) = (self.from, self.to);
        match self.curve {
            FadeCurve::Linear => a + (b - a) * t,
            FadeCurve::EqualPower if b >= a => a + (b - a) * (t * std::f32::consts::FRAC_PI_2).sin(),
            // cos(pi/2) is a hair below zero in f32: a fade out ends on 0.
            FadeCurve::EqualPower => b + (a - b) * (t * std::f32::consts::FRAC_PI_2).cos().max(0.0),
        }
    }

    fn done(&self) -> bool {
        self.t >= 1.0
    }

    /// Scale a block by the fade and move it on by the block's length. The
    /// curve is evaluated at the block's ends and drawn straight between:
    /// a block is under 3 ms, far finer than any fade a person can hear.
    fn apply(&mut self, l: &mut [f32], r: &mut [f32]) {
        let n = l.len();
        let g0 = self.gain();
        if self.done() {
            if g0 != 1.0 {
                for (x, y) in l.iter_mut().zip(r.iter_mut()) {
                    *x *= g0;
                    *y *= g0;
                }
            }
            return;
        }
        // The fade may end partway through the block: glide over the samples
        // it has left, and hold the end for the rest, so it ends on time and
        // not up to a block late.
        let left = ((1.0 - self.t) / self.step).ceil().max(1.0) as usize;
        let m = left.min(n);
        self.t = if m == left { 1.0 } else { (self.t + self.step * m as f32).min(1.0) };
        let g1 = self.gain();
        let inc = (g1 - g0) / m.max(1) as f32;
        for (i, (x, y)) in l.iter_mut().zip(r.iter_mut()).enumerate() {
            let g = if i < m { g0 + inc * (i + 1) as f32 } else { g1 };
            *x *= g;
            *y *= g;
        }
    }
}

struct Voice {
    id: VoiceId,
    source: Source,
    /// Fractional playhead in clip frames — or, for a stream, the fraction
    /// between `prev` and `next`.
    pos: f64,
    params: PlayParams,
    track_idx: usize,
    emitter: DVec3,
    /// Emitter is meaningful (spawned with a position / attached).
    positioned: bool,
    paused: bool,
    /// Fading to silence, then done.
    stopping: bool,
    done: bool,
    cur_l: f32,
    cur_r: f32,
    /// The sends, resolved to track indices, each with the level it is
    /// gliding from; a send to a track that doesn't exist is dropped.
    sends: Vec<SendTap>,
    lowpass: LowPass,
    /// A gain on top of everything else, for fades in and out.
    fade: Fade,
    /// Its voice group: an index into `AudioCore::groups` plus one, so
    /// counting a group and choosing which voice gives way compares
    /// integers. 0 = in no group.
    group: u16,
}

/// A named set of voices sharing one budget (`PlayParams::group`).
struct Group {
    name: String,
    /// The most voices it plays at once; `usize::MAX` = no limit.
    limit: usize,
}

/// The cutoff a voice is filtered at, in Hz (0 = open): the lowest of its own
/// `lowpass`, what distance puts on it, and the world low-pass. `dist` is
/// `None` for a sound with no place in the world, which neither distance nor
/// the world's medium can dull; a sound in the listener's own space
/// (`listener_space`) is in the world for distance but passes the medium by.
fn voice_cutoff(params: &PlayParams, dist: Option<f32>, world_lowpass: f32) -> f32 {
    let mut hz = params.lowpass.max(0.0);
    let mut lower = |c: f32| {
        if c > 0.0 && (hz == 0.0 || c < hz) {
            hz = c;
        }
    };
    if let Some(d) = dist {
        lower(crate::spatial::distance_cutoff(
            params.air_absorption,
            params.lowpass_falloff,
            d,
            params.min_distance,
            params.max_distance,
        ));
        if !params.listener_space {
            lower(world_lowpass);
        }
    }
    hz
}

/// How far a sound is from the listener, if it is in the world: placed (at a
/// point or on a node) and not played flat.
fn world_distance(params: &PlayParams, emitter: Option<DVec3>, listener: &Listener) -> Option<f32> {
    match emitter {
        Some(at) if params.mode != SpatialMode::Flat => Some((at - listener.position).length() as f32),
        _ => None,
    }
}

/// What reaches the listener from a sound before its track: its volume
/// times its distance gain. This is what "the quietest" means when a full
/// group gives a voice up.
fn heard_gain(params: &PlayParams, emitter: Option<DVec3>, listener: &Listener) -> f32 {
    let (mode, at) = match emitter {
        Some(at) => (params.mode, at),
        None => (SpatialMode::Flat, DVec3::ZERO),
    };
    let s = spatialize(
        mode,
        params.falloff,
        params.min_distance,
        params.max_distance,
        params.pan,
        at,
        listener,
    );
    params.volume.clamp(0.0, 4.0) * s.gain
}

impl Voice {
    fn heard(&self, listener: &Listener) -> f32 {
        heard_gain(&self.params, self.positioned.then_some(self.emitter), listener) * self.fade.gain()
    }

    /// Counted against its group: playing or paused, not already fading out.
    fn holds_a_slot(&self, group: u16) -> bool {
        self.group == group && !self.stopping && !self.done
    }
}

/// One resolved send.
struct SendTap {
    track: String,
    idx: usize,
    cur: f32,
    tgt: f32,
}

/// Two one-pole low-passes in series (12 dB an octave), per ear, with a
/// coefficient that glides so a cutoff change never clicks. A coefficient of
/// 1 passes the sound through untouched.
pub(crate) struct LowPass {
    cur: f32,
    tgt: f32,
    z: [f32; 4],
}

impl LowPass {
    pub(crate) fn off() -> Self {
        Self { cur: 1.0, tgt: 1.0, z: [0.0; 4] }
    }

    /// Jump to the target cutoff instead of gliding to it.
    pub(crate) fn snap(&mut self) {
        self.cur = self.tgt;
    }

    /// The cutoff in Hz; 0 (or anything past the band) passes the sound through.
    pub(crate) fn set(&mut self, hz: f32, sample_rate: f32) {
        self.tgt = if hz > 0.0 && hz < sample_rate * 0.45 {
            1.0 - (-std::f32::consts::TAU * hz / sample_rate).exp()
        } else {
            1.0
        };
    }

    pub(crate) fn process(&mut self, l: &mut [f32], r: &mut [f32]) {
        if self.cur >= 0.9999 && self.tgt >= 0.9999 {
            // Passing through: keep the state on the signal so engaging later
            // starts from where the sound is, not from silence.
            if let (Some(&a), Some(&b)) = (l.last(), r.last()) {
                self.z = [a, a, b, b];
            }
            return;
        }
        let n = l.len().max(1) as f32;
        let (start, step) = (self.cur, (self.tgt - self.cur) / n);
        let [mut l1, mut l2, mut r1, mut r2] = self.z;
        for (i, (x, y)) in l.iter_mut().zip(r.iter_mut()).enumerate() {
            let a = start + step * i as f32;
            l1 += a * (*x - l1);
            l2 += a * (l1 - l2);
            r1 += a * (*y - r1);
            r2 += a * (r1 - r2);
            *x = l2;
            *y = r2;
        }
        self.z = [l1, l2, r1, r2];
        self.cur = self.tgt;
    }
}

/// A control-side snapshot of one voice, published after every render.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VoiceStatus {
    pub playing: bool,
    pub paused: bool,
    /// Playhead in seconds.
    pub position_secs: f32,
    /// The gain the listener gets from it: its volume times its distance
    /// falloff, before its track. 0..1 at a volume of 1 or less; 0 while
    /// paused or fading out.
    pub audible: f32,
}

/// Everything the audio thread mixes: voices → tracks → master.
pub struct AudioCore {
    pub sample_rate: f32,
    block: usize,
    pub mixer: MixerDsp,
    voices: Vec<Voice>,
    listener: Listener,
    smooth: f32,
    /// Voice ids that finished since the last `drain_finished`.
    finished: Vec<VoiceId>,
    /// One voice's block, before it is added to its tracks.
    tmp_l: Vec<f32>,
    tmp_r: Vec<f32>,
    /// Every voice group seen since the last reset. A voice holds its group's
    /// place in this list, so the list only grows.
    groups: Vec<Group>,
    /// The listener's medium: a low-pass on every sound out in the world, in
    /// Hz; 0 = clear air.
    world_lowpass: f32,
}

/// Match `params.sends` onto a voice's taps, keeping the level a surviving
/// send is at so a change glides.
fn resolve_sends(mixer: &MixerDsp, old: &[SendTap], params: &PlayParams) -> Vec<SendTap> {
    params
        .sends
        .iter()
        .filter_map(|s| {
            let idx = mixer.find_track(&s.track)?;
            let cur = old.iter().find(|o| o.track == s.track).map_or(0.0, |o| o.cur);
            Some(SendTap { track: s.track.clone(), idx, cur, tgt: s.level.clamp(0.0, 4.0) })
        })
        .collect()
}

impl AudioCore {
    pub fn new(sample_rate: f32, block: usize) -> Self {
        Self {
            sample_rate,
            block,
            mixer: MixerDsp::new(sample_rate, block),
            voices: Vec::with_capacity(MAX_VOICES),
            listener: Listener::default(),
            smooth: (-1.0 / (VOICE_SMOOTH_MS / 1000.0 * sample_rate)).exp(),
            finished: Vec::new(),
            tmp_l: vec![0.0; block],
            tmp_r: vec![0.0; block],
            groups: Vec::with_capacity(MAX_GROUPS),
            world_lowpass: 0.0,
        }
    }

    /// Name a voice group ahead of its first sound. The engine sends each
    /// name here once, from the control side, so the string is moved in
    /// rather than copied on the audio thread, and the list (allocated at
    /// [`MAX_GROUPS`]) never grows there either.
    pub fn add_group(&mut self, name: String) {
        if !name.is_empty()
            && self.groups.len() < MAX_GROUPS
            && !self.groups.iter().any(|g| g.name == name)
        {
            self.groups.push(Group { name, limit: usize::MAX });
        }
    }

    /// A group's place in the list plus one; 0 = no group. A name nobody
    /// added is added here, which copies it: that happens only for a core
    /// driven directly (a test, an offline render), never behind the engine,
    /// which names every group first.
    fn group_slot(&mut self, name: &str) -> u16 {
        if name.is_empty() {
            return 0;
        }
        if let Some(i) = self.groups.iter().position(|g| g.name == name) {
            return i as u16 + 1;
        }
        if self.groups.len() >= MAX_GROUPS {
            return 0;
        }
        self.groups.push(Group { name: name.to_string(), limit: usize::MAX });
        self.groups.len() as u16
    }

    /// How many voices hold a slot in `group`, and which of them gives way
    /// first: the lowest priority, then the quietest at the listener, then
    /// the oldest.
    fn weakest_in(&self, group: u16) -> (usize, Option<(usize, i32, f32)>) {
        let mut held = 0;
        let mut weakest: Option<(usize, i32, f32)> = None;
        for (i, v) in self.voices.iter().enumerate() {
            if !v.holds_a_slot(group) {
                continue;
            }
            held += 1;
            let (priority, heard) = (v.params.priority, v.heard(&self.listener));
            let weaker = match weakest {
                None => true,
                Some((_, p, h)) => priority < p || (priority == p && heard < h),
            };
            if weaker {
                weakest = Some((i, priority, heard));
            }
        }
        (held, weakest)
    }

    /// Make room in a full group for a sound of this priority and loudness.
    /// False when the newcomer is itself the one that gives way: it ranks
    /// below every voice the group is playing.
    fn make_room(&mut self, group: u16, priority: i32, heard: f32) -> bool {
        let limit = self.groups[group as usize - 1].limit;
        let (held, weakest) = self.weakest_in(group);
        if held < limit {
            return true;
        }
        let Some((i, p, h)) = weakest else { return false };
        if priority < p || (priority == p && heard < h) {
            return false;
        }
        // The same declick fade as a stop, so a stolen voice never clicks.
        self.voices[i].stopping = true;
        true
    }

    /// Cap how many voices `group` plays at once; `None` lifts the cap.
    ///
    /// At the cap, a new sound in the group takes the place of the voice
    /// ranking lowest (lowest priority, then quietest at the listener, then
    /// oldest), which fades out. A newcomer ranking below all of them is
    /// dropped instead. Lowering a cap below what is playing fades the
    /// lowest-ranking extras out at once.
    pub fn set_group_limit(&mut self, group: &str, limit: Option<usize>) {
        let slot = self.group_slot(group);
        if slot != 0 {
            self.set_group_slot_limit(slot - 1, limit);
        }
    }

    /// [`Self::set_group_limit`] by the group's place in the order groups
    /// were named (from 0), the way the engine sends it.
    pub fn set_group_slot_limit(&mut self, index: u16, limit: Option<usize>) {
        if index as usize >= self.groups.len() {
            return;
        }
        let slot = index + 1;
        let limit = limit.unwrap_or(usize::MAX);
        self.groups[slot as usize - 1].limit = limit;
        loop {
            let (held, weakest) = self.weakest_in(slot);
            match weakest {
                Some((i, _, _)) if held > limit => self.voices[i].stopping = true,
                _ => break,
            }
        }
    }

    /// Voices playing in `group` right now (paused ones included, ones
    /// fading out not).
    pub fn group_count(&self, group: &str) -> usize {
        match self.groups.iter().position(|g| g.name == group) {
            Some(i) => self.voices.iter().filter(|v| v.holds_a_slot(i as u16 + 1)).count(),
            None => 0,
        }
    }

    /// Every group's voice count, in the order the groups were named,
    /// written over `out`. Give it a buffer with room for [`MAX_GROUPS`] and
    /// it never allocates, so the audio thread publishes it every callback.
    pub fn group_counts(&self, out: &mut Vec<u32>) {
        out.clear();
        out.resize(self.groups.len(), 0);
        for v in &self.voices {
            if v.group != 0 && v.holds_a_slot(v.group) {
                out[v.group as usize - 1] += 1;
            }
        }
    }

    pub fn set_mixer(&mut self, desc: &MixerDesc) {
        self.mixer.apply(desc);
        // Re-resolve voice routing: track indices may have shifted.
        for v in &mut self.voices {
            v.track_idx = self.mixer.track_index(&v.params.track);
            v.sends = resolve_sends(&self.mixer, &v.sends, &v.params);
        }
    }

    pub fn set_listener(&mut self, listener: Listener) {
        self.listener = listener;
    }

    /// Muffle the world, not the cockpit: a low-pass at `hz` on every sound
    /// out in the world (placed, and not flat), for a listener under water or
    /// in a vacuum suit. A `listener_space` sound passes it by, and so does a
    /// flat one (music, UI). 0 = off. It joins each sound's own cutoffs (the
    /// lowest wins) and glides there over a block, so it never clicks.
    pub fn set_world_lowpass(&mut self, hz: f32) {
        self.world_lowpass = if hz.is_finite() { hz.max(0.0) } else { 0.0 };
    }

    /// Start a voice. `emitter` = None means the sound has no world position
    /// (it plays as Flat regardless of the requested mode).
    pub fn play(&mut self, id: VoiceId, clip: ClipRef, emitter: Option<DVec3>, params: PlayParams) {
        self.start(id, Source::Clip(clip), emitter, params);
    }

    /// Start a voice fed by a live stream instead of a decoded clip — a remote
    /// player's microphone.
    ///
    /// It never finishes on its own. A clip ends when it runs out of samples;
    /// a stream running out of samples means the network is late, and a voice
    /// that ended cannot be resumed — the player would go silent mid-sentence
    /// and stay that way. It plays silence and waits, until something stops it.
    pub fn play_stream(
        &mut self,
        id: VoiceId,
        ring: StreamRef,
        emitter: Option<DVec3>,
        params: PlayParams,
    ) {
        self.start(id, Source::Stream { ring, prev: 0.0, next: 0.0 }, emitter, params);
    }

    /// Start a voice on a clip that a decoder thread is reading as it plays
    /// ([`crate::clip_stream`]). It starts at the frame the stream was made
    /// to start at, once the first of it has been decoded, and plays exactly
    /// as the same clip decoded whole would: same rate handling, same loop
    /// point, same end.
    pub fn play_streamed(&mut self, id: VoiceId, stream: std::sync::Arc<ClipStream>, emitter: Option<DVec3>, params: PlayParams) {
        let reader = StreamReader::new(stream);
        reader.set_looping(params.end == EndBehavior::Loop);
        self.start(id, Source::Streamed(reader), emitter, params);
    }

    /// Fade a voice from `from` (or wherever its fade is now) to `to` over
    /// `secs`, ending it at the end when `stop` is set. See [`Fade`].
    pub fn fade(&mut self, id: VoiceId, from: Option<f32>, to: f32, secs: f32, curve: FadeCurve, stop: bool) {
        let sr = self.sample_rate;
        if let Some(v) = self.voice_mut(id) {
            let from = from.unwrap_or_else(|| v.fade.gain());
            v.fade = Fade::new(from, to, secs, sr, curve, stop);
        }
    }

    fn start(&mut self, id: VoiceId, source: Source, emitter: Option<DVec3>, params: PlayParams) {
        if self.voices.len() >= MAX_VOICES {
            self.finished.push(id);
            return;
        }
        let group = self.group_slot(&params.group);
        if group != 0 {
            let heard = heard_gain(&params, emitter, &self.listener);
            if !self.make_room(group, params.priority, heard) {
                self.finished.push(id);
                return;
            }
        }
        let sends = resolve_sends(&self.mixer, &[], &params);
        let mut lowpass = LowPass::off();
        let dist = world_distance(&params, emitter, &self.listener);
        lowpass.set(voice_cutoff(&params, dist, self.world_lowpass), self.sample_rate);
        // A sound that starts muffled starts muffled, not gliding into it.
        lowpass.cur = lowpass.tgt;
        let pos = match &source {
            Source::Streamed(r) => r.origin() as f64,
            _ => 0.0,
        };
        self.voices.push(Voice {
            id,
            source,
            pos,
            fade: Fade::NONE,
            track_idx: self.mixer.track_index(&params.track),
            sends,
            lowpass,
            group,
            params,
            emitter: emitter.unwrap_or(DVec3::ZERO),
            positioned: emitter.is_some(),
            paused: false,
            stopping: false,
            done: false,
            cur_l: 0.0,
            cur_r: 0.0,
        });
    }

    fn voice_mut(&mut self, id: VoiceId) -> Option<&mut Voice> {
        self.voices.iter_mut().find(|v| v.id == id)
    }

    /// Begin the declick fade-out; the voice reports finished when silent.
    pub fn stop(&mut self, id: VoiceId) {
        if let Some(v) = self.voice_mut(id) {
            v.stopping = true;
        }
    }

    pub fn stop_all(&mut self) {
        for v in &mut self.voices {
            v.stopping = true;
        }
    }

    pub fn set_paused(&mut self, id: VoiceId, paused: bool) {
        if let Some(v) = self.voice_mut(id) {
            v.paused = paused;
        }
    }

    pub fn move_voice(&mut self, id: VoiceId, pos: DVec3) {
        if let Some(v) = self.voice_mut(id) {
            v.emitter = pos;
            v.positioned = true;
        }
    }

    pub fn seek(&mut self, id: VoiceId, secs: f32) {
        if let Some(v) = self.voice_mut(id) {
            match &mut v.source {
                Source::Clip(clip) => {
                    let frames = clip.frames() as f64;
                    v.pos = (secs.max(0.0) as f64 * clip.sample_rate as f64).min(frames);
                }
                // The decoder moves to the frame; the voice waits for it.
                Source::Streamed(r) => {
                    let mut frame = (secs.max(0.0) as f64 * r.sample_rate() as f64) as u64;
                    if let Some(pass) = r.pass_frames() {
                        frame = frame.min(pass);
                    }
                    r.seek(frame);
                    v.pos = frame as f64;
                }
                // A live stream has no timeline to seek within — the only
                // audio that exists is what has arrived. Ignored rather than
                // clamped to zero, which would restart the interpolation
                // window for nothing.
                Source::Stream { .. } => {}
            }
        }
    }

    /// Update a voice's tunables in place (volume, pitch, pan, spatial…).
    /// The clip and id stay; routing re-resolves if the track changed.
    pub fn update_params(&mut self, id: VoiceId, params: PlayParams) {
        let idx = self.mixer.track_index(&params.track);
        let sr = self.sample_rate;
        let group = self.group_slot(&params.group);
        let Some(pos) = self.voices.iter().position(|v| v.id == id) else { return };
        let sends = resolve_sends(&self.mixer, &self.voices[pos].sends, &params);
        let v = &mut self.voices[pos];
        let dist = world_distance(&params, v.positioned.then_some(v.emitter), &self.listener);
        v.lowpass.set(voice_cutoff(&params, dist, self.world_lowpass), sr);
        v.group = group;
        v.params = params;
        v.track_idx = idx;
        v.sends = sends;
    }

    /// Snapshot a voice's state (None once fully finished and drained).
    pub fn status(&self, id: VoiceId) -> Option<VoiceStatus> {
        self.voices.iter().find(|v| v.id == id).map(|v| VoiceStatus {
            playing: !v.done && !v.paused,
            paused: v.paused,
            // A stream has no position: it is not partway through anything.
            position_secs: v.source.position_secs(v.pos),
            audible: if v.done || v.paused || v.stopping { 0.0 } else { v.heard(&self.listener) },
        })
    }

    /// Ids that finished since last call (their nodes may want to despawn).
    pub fn drain_finished(&mut self, out: &mut Vec<VoiceId>) {
        out.append(&mut self.finished);
    }

    pub fn active_voices(&self) -> usize {
        self.voices.len()
    }

    /// Stop everything immediately and clear all DSP state.
    pub fn reset(&mut self) {
        for v in self.voices.drain(..) {
            self.finished.push(v.id);
        }
        // Group limits and the medium belong to the play session that set them.
        self.groups.clear();
        self.world_lowpass = 0.0;
        self.mixer.reset();
    }

    /// Render planar stereo output. Any length — chunks internally.
    pub fn render(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        let mut at = 0;
        let total = out_l.len().min(out_r.len());
        while at < total {
            let n = (total - at).min(self.block);
            self.render_block(n);
            let (ml, mr) = (&mut out_l[at..at + n], &mut out_r[at..at + n]);
            self.mixer.process(ml, mr);
            at += n;
        }
        // Reap finished voices after the chunk loop, not per block, to keep
        // the hot loop tight.
        let finished = &mut self.finished;
        self.voices.retain(|v| {
            if v.done {
                finished.push(v.id);
            }
            !v.done
        });
    }

    /// Mix every live voice into its track's input buffer for `n` frames,
    /// and into the tracks it sends to.
    fn render_block(&mut self, n: usize) {
        let smooth = self.smooth;
        let Self { mixer, voices, listener, tmp_l, tmp_r, sample_rate, world_lowpass, .. } = self;
        for v in voices.iter_mut() {
            if v.done || v.paused {
                continue;
            }
            // Spatialize once per block (listener/emitters move per frame,
            // not per sample); the per-sample smoother hides the steps.
            let mode = if v.positioned { v.params.mode } else { SpatialMode::Flat };
            let s = spatialize(
                mode,
                v.params.falloff,
                v.params.min_distance,
                v.params.max_distance,
                v.params.pan,
                v.emitter,
                listener,
            );
            let vol = if v.stopping { 0.0 } else { v.params.volume.clamp(0.0, 4.0) * s.gain };
            let (pl, pr) = pan_gains(s.pan);
            let (tgt_l, tgt_r) = (vol * pl, vol * pr);
            // The low-pass follows the distance block by block, like the gain:
            // the filter glides its coefficient across the block, so a sound
            // moving away dulls smoothly.
            let dist = world_distance(&v.params, v.positioned.then_some(v.emitter), listener);
            v.lowpass.set(voice_cutoff(&v.params, dist, *world_lowpass), *sample_rate);

            let step = v.source.sample_rate() as f64 / *sample_rate as f64
                * v.params.pitch.clamp(0.05, 8.0) as f64;
            let looping = v.params.end == EndBehavior::Loop;
            let (buf_l, buf_r) = (&mut tmp_l[..n], &mut tmp_r[..n]);
            buf_l.fill(0.0);
            buf_r.fill(0.0);

            let mut cur_l = v.cur_l;
            let mut cur_r = v.cur_r;
            let mut pos = v.pos;
            // Two loops rather than one with a branch in it: the clip path is
            // every sound in the game and stays exactly as tight as it was.
            match &mut v.source {
                Source::Clip(clip) => {
                    let frames = clip.frames() as f64;
                    for i in 0..n {
                        if pos >= frames {
                            if looping && frames > 0.0 {
                                pos -= frames;
                            } else {
                                v.done = true;
                                break;
                            }
                        }
                        let (sl, sr) = clip.sample_at(pos);
                        cur_l = tgt_l + smooth * (cur_l - tgt_l);
                        cur_r = tgt_r + smooth * (cur_r - tgt_r);
                        buf_l[i] = sl * cur_l;
                        buf_r[i] = sr * cur_r;
                        pos += step;
                    }
                }
                Source::Streamed(reader) => {
                    reader.set_looping(looping);
                    let pass = reader.pass_frames();
                    if reader.failed() {
                        v.done = true;
                    }
                    for i in 0..n {
                        if v.done {
                            break;
                        }
                        // Not looping: the end of the pass is the end, exactly
                        // where a decoded clip's would be, even if the decoder
                        // ran on into a next pass while the loop was on.
                        if !looping && pass.is_some_and(|p| pos >= p as f64) {
                            v.done = true;
                            break;
                        }
                        let (sl, sr) = match reader.frame_at(pos) {
                            Read::Frame(l, r) => (l, r),
                            Read::End => {
                                v.done = true;
                                break;
                            }
                            // Not decoded yet: hold the place and play the
                            // rest of the block silent, rather than skip.
                            Read::Starved => break,
                        };
                        cur_l = tgt_l + smooth * (cur_l - tgt_l);
                        cur_r = tgt_r + smooth * (cur_r - tgt_r);
                        buf_l[i] = sl * cur_l;
                        buf_r[i] = sr * cur_r;
                        pos += step;
                    }
                }
                // A live stream is consumed, not indexed: `pos` is the fraction
                // between the two samples bracketing the read head, and the
                // head advances by pulling from the ring. Mono in, so both ears
                // get the same sample and the panner does the placing.
                Source::Stream { ring, prev, next } => {
                    for i in 0..n {
                        while pos >= 1.0 {
                            *prev = *next;
                            // Nothing there = the network is late. Ease toward
                            // silence instead of holding the last sample, which
                            // would buzz, or jumping to zero, which would click.
                            *next = ring.pop().unwrap_or(*next * 0.5);
                            pos -= 1.0;
                        }
                        let s = *prev + (*next - *prev) * pos as f32;
                        cur_l = tgt_l + smooth * (cur_l - tgt_l);
                        cur_r = tgt_r + smooth * (cur_r - tgt_r);
                        buf_l[i] = s * cur_l;
                        buf_r[i] = s * cur_r;
                        pos += step;
                    }
                }
            }
            v.lowpass.process(buf_l, buf_r);
            v.fade.apply(buf_l, buf_r);
            // The dry path, then each wet tap. A stream's samples are pulled
            // from its ring once, above, and handed to every track here: two
            // voices on one ring would split the samples between them.
            let (dl, dr) = mixer.input(v.track_idx);
            for i in 0..n {
                dl[i] += buf_l[i];
                dr[i] += buf_r[i];
            }
            let stopping = v.stopping;
            for tap in &mut v.sends {
                let tgt = if stopping { 0.0 } else { tap.tgt };
                if tap.cur == 0.0 && tgt == 0.0 {
                    continue;
                }
                let (start, inc) = (tap.cur, (tgt - tap.cur) / n.max(1) as f32);
                let (sl, sr) = mixer.input(tap.idx);
                for i in 0..n {
                    let g = start + inc * i as f32;
                    sl[i] += buf_l[i] * g;
                    sr[i] += buf_r[i] * g;
                }
                tap.cur = tgt;
            }
            v.pos = pos;
            v.cur_l = cur_l;
            v.cur_r = cur_r;
            if v.stopping && cur_l.abs() < 1e-4 && cur_r.abs() < 1e-4 {
                v.done = true;
            }
            // A fade out that was asked to stop the sound has reached the
            // bottom: this block ended on silence, so there is nothing to
            // declick.
            if v.fade.stop && v.fade.done() {
                v.done = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clip::Clip;
    use std::sync::Arc;

    fn tone_clip(sr: u32, secs: f32) -> ClipRef {
        let n = (sr as f32 * secs) as usize;
        Arc::new(Clip {
            sample_rate: sr,
            channels: 1,
            samples: (0..n)
                .map(|i| (std::f32::consts::TAU * 440.0 * i as f32 / sr as f32).sin() * 0.5)
                .collect(),
        })
    }

    #[test]
    fn one_shot_plays_and_finishes() {
        let mut core = AudioCore::new(48_000.0, 128);
        core.play(1, tone_clip(48_000, 0.05), None, PlayParams::default());
        let mut l = vec![0.0f32; 4800];
        let mut r = vec![0.0f32; 4800];
        core.render(&mut l, &mut r);
        assert!(l.iter().any(|s| s.abs() > 0.01), "no audible output");
        assert_eq!(core.active_voices(), 0, "one-shot should have finished");
        let mut fin = Vec::new();
        core.drain_finished(&mut fin);
        assert_eq!(fin, vec![1]);
    }

    /// A remote player's microphone has to be an ordinary sound: spatialised,
    /// routed through a mixer track, pannable. If it needed its own playback
    /// path, none of the mixer's effects would reach it and "make the killer's
    /// voice a monster with the effects you already have" would be a rewrite.
    #[test]
    fn a_stream_plays_as_an_ordinary_voice() {
        let mut core = AudioCore::new(48_000.0, 128);
        let ring = crate::stream::StreamRing::new(8192);
        ring.push(&vec![0.5f32; 4096]);
        core.play_stream(1, Arc::clone(&ring), None, PlayParams::default());
        let (mut l, mut r) = (vec![0.0f32; 1024], vec![0.0f32; 1024]);
        core.render(&mut l, &mut r);
        assert!(l.iter().any(|s| s.abs() > 0.05), "the stream never reached the mix");
        assert_eq!(core.active_voices(), 1, "a stream does not finish on its own");
    }

    /// The failure that would be worst in the field: a late packet must not end
    /// the voice. A finished voice cannot be resumed, so the player would go
    /// silent mid-sentence and stay silent for the rest of the match.
    #[test]
    fn an_empty_stream_goes_quiet_but_never_finishes() {
        let mut core = AudioCore::new(48_000.0, 128);
        let ring = crate::stream::StreamRing::new(1024);
        core.play_stream(1, Arc::clone(&ring), None, PlayParams::default());
        let (mut l, mut r) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
        core.render(&mut l, &mut r); // 100 ms of nothing arriving
        assert_eq!(core.active_voices(), 1, "still playing, just silent");
        assert!(ring.starved() > 0, "and the starvation is on the record");

        // Audio arrives late; the same voice picks it straight back up.
        ring.push(&vec![0.6f32; 4096]);
        let (mut l2, mut r2) = (vec![0.0f32; 2048], vec![0.0f32; 2048]);
        core.render(&mut l2, &mut r2);
        assert!(l2.iter().any(|s| s.abs() > 0.05), "the voice came back");
    }

    /// Distance falloff is the whole feature for proximity voice — this is what
    /// makes hearing someone mean they are near you.
    #[test]
    fn a_positioned_stream_gets_quieter_with_distance() {
        let level = |at: f64| {
            let mut core = AudioCore::new(48_000.0, 128);
            let ring = crate::stream::StreamRing::new(16384);
            ring.push(&vec![0.5f32; 8192]);
            let mut p = PlayParams { mode: SpatialMode::Distance, ..Default::default() };
            p.min_distance = 1.0;
            p.max_distance = 40.0;
            core.play_stream(1, ring, Some(DVec3::new(at, 0.0, 0.0)), p);
            let (mut l, mut r) = (vec![0.0f32; 2048], vec![0.0f32; 2048]);
            core.render(&mut l, &mut r);
            l.iter().map(|s| s.abs()).fold(0.0f32, f32::max)
        };
        let near = level(1.0);
        let far = level(30.0);
        assert!(near > 0.05, "a speaker at arm's length should be plainly audible: {near}");
        assert!(far < near * 0.5, "near {near} vs far {far} — distance must matter");
    }

    /// A stream is not partway through anything, and asking it to seek must not
    /// disturb it.
    #[test]
    fn a_stream_has_no_position_and_ignores_seeking() {
        let mut core = AudioCore::new(48_000.0, 128);
        let ring = crate::stream::StreamRing::new(4096);
        ring.push(&vec![0.5f32; 2048]);
        core.play_stream(7, ring, None, PlayParams::default());
        core.seek(7, 12.0);
        let st = core.status(7).expect("still playing");
        assert_eq!(st.position_secs, 0.0);
        assert!(st.playing);
    }

    fn mixer_with(tracks: &[(&str, bool)]) -> MixerDesc {
        let mut d = MixerDesc::default();
        for (name, muted) in tracks {
            let mut t = crate::mixer::TrackDesc::new(*name);
            t.muted = *muted;
            d.tracks.push(t);
        }
        d
    }

    fn peak(l: &[f32]) -> f32 {
        l.iter().map(|s| s.abs()).fold(0.0, f32::max)
    }

    /// **One stream, heard dry and in a reverb at once.** A voice sends into
    /// another track as well as its own, at the send's level, and its ring is
    /// read once: a second engine voice on the same ring would split the
    /// samples between them instead.
    #[test]
    fn a_stream_sends_to_a_second_track_and_is_read_once() {
        // Dry path muted or not, send track muted or not: each alone.
        let run = |dry_muted: bool, wet_muted: bool, send: f32| {
            let mut core = AudioCore::new(48_000.0, 128);
            core.set_mixer(&mixer_with(&[("Voice", dry_muted), ("Verb", wet_muted)]));
            let ring = crate::stream::StreamRing::new(48_000);
            ring.push(&vec![0.5f32; 24_000]);
            let mut p = PlayParams { track: "Voice".into(), ..Default::default() };
            p.set_send("Verb", send);
            core.play_stream(1, Arc::clone(&ring), None, p);
            let (mut l, mut r) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
            core.render(&mut l, &mut r);
            (peak(&l[2400..]), ring.len())
        };
        let (dry, left_dry) = run(false, true, 0.5);
        let (wet, left_wet) = run(true, false, 0.5);
        let (none, _) = run(true, false, 0.0);
        assert!(dry > 0.1, "the dry path is silent: {dry}");
        assert!((wet / dry - 0.5).abs() < 0.02, "the send is {wet} against a dry {dry}, not half");
        assert!(none < 1e-4, "no send, and the reverb track still heard it: {none}");
        assert_eq!(left_dry, left_wet, "the send read the ring a second time");
    }

    /// A send to a track that doesn't exist is dropped. Falling back to Master,
    /// as a voice's own track does, would play the sound twice as loud.
    #[test]
    fn a_send_to_a_missing_track_is_dropped_not_doubled() {
        let run = |send: Option<&str>| {
            let mut core = AudioCore::new(48_000.0, 128);
            let mut p = PlayParams::default();
            if let Some(t) = send {
                p.set_send(t, 1.0);
            }
            core.play(1, tone_clip(48_000, 0.2), None, p);
            let (mut l, mut r) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
            core.render(&mut l, &mut r);
            peak(&l[2400..])
        };
        let plain = run(None);
        let missing = run(Some("Nope"));
        assert!((missing - plain).abs() < 1e-4, "{missing} vs {plain}");
    }

    /// **The low-pass muffles.** A high tone through a 500 Hz cutoff is a
    /// fraction of itself; a low one is nearly untouched.
    #[test]
    fn a_lowpass_cuts_the_highs_and_keeps_the_lows() {
        let tone = |hz: f32| {
            let n = 48_000 / 5;
            Arc::new(Clip {
                sample_rate: 48_000,
                channels: 1,
                samples: (0..n).map(|i| (std::f32::consts::TAU * hz * i as f32 / 48_000.0).sin() * 0.5).collect(),
            })
        };
        let run = |hz: f32, lowpass: f32| {
            let mut core = AudioCore::new(48_000.0, 128);
            core.play(1, tone(hz), None, PlayParams { lowpass, ..Default::default() });
            let (mut l, mut r) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
            core.render(&mut l, &mut r);
            peak(&l[2400..])
        };
        let (high, high_cut) = (run(5000.0, 0.0), run(5000.0, 500.0));
        let (low, low_cut) = (run(100.0, 0.0), run(100.0, 500.0));
        assert!(high_cut < high * 0.05, "5 kHz through 500 Hz kept {high_cut} of {high}");
        assert!(low_cut > low * 0.9, "100 Hz through 500 Hz kept only {low_cut} of {low}");
    }

    /// **A bus low-pass muffles everything on that bus, and nothing else.**
    /// A 4 kHz tone on SFX through SFX's 500 Hz cutoff — set on a running
    /// mixer, as a script does — is a fraction of itself; the same tone on
    /// Music is untouched.
    #[test]
    fn a_bus_lowpass_cuts_a_high_tone_on_that_bus_only() {
        let tone = || {
            let n = 48_000 / 5;
            Arc::new(Clip {
                sample_rate: 48_000,
                channels: 1,
                samples: (0..n).map(|i| (std::f32::consts::TAU * 4000.0 * i as f32 / 48_000.0).sin() * 0.5).collect(),
            })
        };
        let run = |bus_lowpass: f32, track: &str| {
            let mut core = AudioCore::new(48_000.0, 128);
            let mixer = |lowpass: f32| crate::MixerDesc {
                master: crate::TrackDesc::new(crate::MASTER),
                tracks: vec![crate::TrackDesc { lowpass, ..crate::TrackDesc::new("SFX") }, crate::TrackDesc::new("Music")],
            };
            core.mixer.apply(&mixer(0.0));
            core.mixer.apply(&mixer(bus_lowpass));
            core.play(1, tone(), None, PlayParams { track: track.into(), ..Default::default() });
            let (mut l, mut r) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
            core.render(&mut l, &mut r);
            peak(&l[2400..])
        };
        let (open, cut) = (run(0.0, "SFX"), run(500.0, "SFX"));
        assert!(open > 0.1, "the fixture: the tone reaches the output ({open})");
        assert!(cut < open * 0.05, "4 kHz through SFX's 500 Hz low-pass kept {cut} of {open}");
        let other = run(500.0, "Music");
        assert!((other - open).abs() < open * 0.02, "SFX's low-pass changed Music: {other} vs {open}");
    }

    /// A looping sine at `hz`, for measuring what a filter leaves of it.
    fn sine(hz: f32) -> ClipRef {
        let n = 48_000;
        Arc::new(Clip {
            sample_rate: 48_000,
            channels: 1,
            samples: (0..n).map(|i| (std::f32::consts::TAU * hz * i as f32 / 48_000.0).sin() * 0.5).collect(),
        })
    }

    /// The peak of the second half of 100 ms of a looping tone, played at
    /// `at` with these params, then moved to `then` (if given) for another
    /// 100 ms: what reaches the ear once the filter has settled.
    fn heard_peak(hz: f32, at: Option<DVec3>, params: PlayParams, then: Option<DVec3>) -> f32 {
        let mut core = AudioCore::new(48_000.0, 128);
        core.play(1, sine(hz), at, PlayParams { end: EndBehavior::Loop, ..params });
        let (mut l, mut r) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
        core.render(&mut l, &mut r);
        if let Some(p) = then {
            core.move_voice(1, p);
            core.render(&mut l, &mut r);
        }
        peak(&l[2400..]).max(peak(&r[2400..]))
    }

    /// **Air absorption dulls a far sound's highs and leaves its lows.** The
    /// same 6 kHz tone 60 m off, with and without `air_absorption`: with it
    /// the tone is a fraction of itself (distance gain is the same in both,
    /// so it cancels); a 100 Hz tone barely changes; and close up, inside
    /// `min_distance`, nothing is cut at all.
    #[test]
    fn air_absorption_dulls_a_far_sound_and_spares_a_near_one() {
        let params = |k: f32| PlayParams {
            air_absorption: k,
            mode: SpatialMode::Distance,
            min_distance: 2.0,
            max_distance: 200.0,
            falloff: crate::Falloff::Linear,
            ..Default::default()
        };
        let far = Some(DVec3::new(0.0, 0.0, -60.0));
        let (high, high_air) = (heard_peak(6000.0, far, params(0.0), None), heard_peak(6000.0, far, params(0.5), None));
        let (low, low_air) = (heard_peak(100.0, far, params(0.0), None), heard_peak(100.0, far, params(0.5), None));
        assert!(high > 0.05, "the fixture: the far tone is heard at all ({high})");
        assert!(high_air < high * 0.25, "6 kHz at 60 m through k=0.5 kept {high_air} of {high}");
        assert!(low_air > low * 0.9, "100 Hz at 60 m kept only {low_air} of {low}");
        let near = Some(DVec3::new(0.0, 0.0, -1.0));
        let (open, near_air) = (heard_peak(6000.0, near, params(0.0), None), heard_peak(6000.0, near, params(0.5), None));
        assert!((near_air - open).abs() < open * 0.01, "inside minDistance it cut {near_air} vs {open}");
    }

    /// **The cutoff follows the sound as it moves**, block by block, both
    /// ways: a tone that starts close and is moved far is dulled, and one
    /// that starts far and is moved close opens back up.
    #[test]
    fn a_distance_lowpass_follows_a_moving_sound() {
        let params = PlayParams {
            lowpass_falloff: Some(crate::LowpassFalloff { near: 20_000.0, far: 100.0 }),
            mode: SpatialMode::Distance,
            min_distance: 2.0,
            max_distance: 100.0,
            falloff: crate::Falloff::Linear,
            ..Default::default()
        };
        let (near, far) = (DVec3::new(0.0, 0.0, -1.0), DVec3::new(0.0, 0.0, -60.0));
        // Without the curve, as the distance gain alone leaves it.
        let plain = PlayParams { lowpass_falloff: None, ..params.clone() };
        let gain_only = heard_peak(5000.0, Some(near), plain.clone(), Some(far));
        let moved_away = heard_peak(5000.0, Some(near), params.clone(), Some(far));
        assert!(gain_only > 0.005, "the fixture: the moved tone is heard at all ({gain_only})");
        assert!(moved_away < gain_only * 0.1, "moved far, it kept {moved_away} of {gain_only}");
        let came_back = heard_peak(5000.0, Some(far), params, Some(near));
        let close_plain = heard_peak(5000.0, Some(far), plain, Some(near));
        assert!(came_back > close_plain * 0.9, "moved close, it stayed dull: {came_back} vs {close_plain}");
    }

    /// **Distance cannot dull a sound that is not in the world**: a flat
    /// sound, or one with no position, ignores both options, and a sound's
    /// own `lowpass` still applies beside them (the lower cutoff wins).
    #[test]
    fn a_flat_sound_has_no_distance_lowpass_and_its_own_lowpass_still_counts() {
        let curve = PlayParams {
            air_absorption: 1.0,
            lowpass_falloff: Some(crate::LowpassFalloff { near: 300.0, far: 300.0 }),
            ..Default::default()
        };
        let open = heard_peak(5000.0, None, PlayParams::default(), None);
        assert!((heard_peak(5000.0, None, curve.clone(), None) - open).abs() < open * 0.01, "no position, yet cut");
        let flat = PlayParams { mode: SpatialMode::Flat, ..curve.clone() };
        let at = Some(DVec3::new(0.0, 0.0, -40.0));
        assert!((heard_peak(5000.0, at, flat, None) - open).abs() < open * 0.01, "flat, yet cut");
        let own = PlayParams { lowpass: 300.0, air_absorption: 0.001, ..Default::default() };
        let near = Some(DVec3::new(0.0, 0.0, -1.0));
        assert!(heard_peak(5000.0, near, own, None) < open * 0.05, "its own 300 Hz low-pass was lost");
    }

    /// The settled peak of a looping 5 kHz tone with the world low-pass at
    /// `world` Hz, set before the sound starts (`before`) or once it is
    /// playing.
    fn through_the_medium(world: f32, before: bool, at: Option<DVec3>, params: PlayParams) -> f32 {
        let mut core = AudioCore::new(48_000.0, 128);
        if before {
            core.set_world_lowpass(world);
        }
        core.play(1, sine(5000.0), at, PlayParams { end: EndBehavior::Loop, ..params });
        let (mut l, mut r) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
        core.render(&mut l, &mut r);
        if !before {
            core.set_world_lowpass(world);
            core.render(&mut l, &mut r);
        }
        peak(&l[2400..]).max(peak(&r[2400..]))
    }

    /// **The world low-pass muffles the world and spares the cockpit.** A
    /// 5 kHz tone placed in the world goes dull under a 500 Hz medium; the
    /// same tone marked `listener_space`, and a flat one, are untouched.
    #[test]
    fn the_world_lowpass_muffles_world_sounds_and_spares_listener_space_ones() {
        let at = Some(DVec3::new(0.0, 0.0, -1.0));
        let world = PlayParams::default();
        let helmet = PlayParams { listener_space: true, ..Default::default() };
        let open = through_the_medium(0.0, true, at, world.clone());
        assert!(open > 0.1, "the fixture: the tone is heard ({open})");
        let muffled = through_the_medium(500.0, true, at, world.clone());
        assert!(muffled < open * 0.05, "a world sound under a 500 Hz medium kept {muffled} of {open}");
        let spared = through_the_medium(500.0, true, at, helmet);
        assert!((spared - open).abs() < open * 0.01, "a listener-space sound was muffled: {spared} vs {open}");
        let flat = through_the_medium(500.0, true, None, PlayParams::default());
        let flat_open = through_the_medium(0.0, true, None, PlayParams::default());
        assert!((flat - flat_open).abs() < flat_open * 0.01, "a flat sound was muffled: {flat} vs {flat_open}");
        // Set while the sound plays, as a dive would: it takes hold, and 0
        // clears it.
        assert!(through_the_medium(500.0, false, at, world.clone()) < open * 0.05, "set mid-sound, it did nothing");
        assert!((through_the_medium(0.0, false, at, world) - open).abs() < open * 0.01, "0 did not clear it");
    }

    /// **The world low-pass joins a sound's own cutoffs: the lowest wins.**
    /// Under a 4 kHz medium, a sound with its own 300 Hz low-pass sounds as
    /// it does with that alone; a sound whose distance cutoff is the lower
    /// keeps it. And a reset (Play stopped) clears the medium.
    #[test]
    fn the_world_lowpass_and_a_sounds_own_cutoffs_take_the_lowest() {
        let at = Some(DVec3::new(0.0, 0.0, -1.0));
        let own = PlayParams { lowpass: 300.0, ..Default::default() };
        let alone = through_the_medium(0.0, true, at, own.clone());
        let both = through_the_medium(4000.0, true, at, own);
        assert!((both - alone).abs() < alone * 0.05 + 1e-4, "own 300 Hz under a 4 kHz medium: {both} vs {alone}");
        let medium_only = through_the_medium(4000.0, true, at, PlayParams::default());
        assert!(both < medium_only * 0.5, "the medium overrode the lower own cutoff: {both} vs {medium_only}");

        let mut core = AudioCore::new(48_000.0, 128);
        core.set_world_lowpass(500.0);
        core.reset();
        core.play(1, sine(5000.0), at, PlayParams { end: EndBehavior::Loop, ..Default::default() });
        let (mut l, mut r) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
        core.render(&mut l, &mut r);
        let open = through_the_medium(0.0, true, at, PlayParams::default());
        assert!((peak(&l[2400..]) - open).abs() < open * 0.01, "the medium outlived a reset");
    }

    /// **`audible` is what the listener gets: volume times distance gain.**
    /// A flat sound at half volume reads 0.5; a placed one reads its volume
    /// times the falloff at its distance, and follows it when it moves; a
    /// paused or stopping one reads 0.
    #[test]
    fn audible_is_the_volume_times_the_distance_gain() {
        let mut core = AudioCore::new(48_000.0, 128);
        let loop_at = |volume: f32| PlayParams {
            volume,
            end: EndBehavior::Loop,
            min_distance: 2.0,
            max_distance: 100.0,
            falloff: crate::Falloff::Linear,
            ..Default::default()
        };
        core.play(1, tone_clip(48_000, 0.5), None, loop_at(0.5));
        core.play(2, tone_clip(48_000, 0.5), Some(DVec3::new(0.0, 0.0, -51.0)), loop_at(0.8));
        let heard = |core: &AudioCore, id| core.status(id).unwrap().audible;
        assert!((heard(&core, 1) - 0.5).abs() < 1e-6, "a flat sound at half volume: {}", heard(&core, 1));
        let want = 0.8 * crate::spatial::distance_gain(crate::Falloff::Linear, 51.0, 2.0, 100.0);
        assert!(want > 0.1 && want < 0.6, "the fixture: a gain well inside the range ({want})");
        assert!((heard(&core, 2) - want).abs() < 1e-5, "placed 51 m off: {} vs {want}", heard(&core, 2));
        core.move_voice(2, DVec3::new(0.0, 0.0, -1.0));
        assert!((heard(&core, 2) - 0.8).abs() < 1e-6, "moved inside minDistance: {}", heard(&core, 2));
        core.set_paused(1, true);
        core.stop(2);
        assert_eq!((heard(&core, 1), heard(&core, 2)), (0.0, 0.0), "paused and stopping sounds are not heard");
    }

    /// Twenty looping voices' worth of render, to let a stolen voice fade out
    /// and be reaped.
    fn settle(core: &mut AudioCore) {
        let (mut l, mut r) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
        core.render(&mut l, &mut r);
    }

    fn looped(group: &str, priority: i32, volume: f32) -> PlayParams {
        PlayParams {
            group: group.into(),
            priority,
            volume,
            end: EndBehavior::Loop,
            mode: SpatialMode::Flat,
            ..Default::default()
        }
    }

    fn drained(core: &mut AudioCore) -> Vec<VoiceId> {
        let mut fin = Vec::new();
        core.drain_finished(&mut fin);
        fin.sort();
        fin
    }

    /// **A full group gives up its lowest-priority voice.** Three voices in
    /// a group capped at three, a fourth arrives: the one with the lowest
    /// priority fades out and reports finished, whatever its loudness.
    #[test]
    fn a_full_group_gives_up_its_lowest_priority_voice() {
        let mut core = AudioCore::new(48_000.0, 128);
        core.set_group_limit("water", Some(3));
        core.play(1, tone_clip(48_000, 0.5), None, looped("water", 5, 0.1));
        core.play(2, tone_clip(48_000, 0.5), None, looped("water", 1, 1.0));
        core.play(3, tone_clip(48_000, 0.5), None, looped("water", 5, 0.2));
        assert_eq!(core.group_count("water"), 3);
        core.play(4, tone_clip(48_000, 0.5), None, looped("water", 2, 0.5));
        assert_eq!(core.group_count("water"), 3, "the group went over its limit");
        settle(&mut core);
        assert_eq!(drained(&mut core), vec![2], "the loud priority-1 voice is the one that goes");
        assert_eq!(core.active_voices(), 3);
    }

    /// **Among equals, the quietest at the listener goes** — by what the
    /// listener gets, so a loud sound far away loses to a soft one close by.
    #[test]
    fn among_equal_priorities_the_quietest_at_the_listener_goes() {
        let mut core = AudioCore::new(48_000.0, 128);
        core.set_group_limit("hits", Some(2));
        let spatial = |volume: f32| PlayParams {
            group: "hits".into(),
            volume,
            end: EndBehavior::Loop,
            min_distance: 1.0,
            max_distance: 100.0,
            falloff: crate::Falloff::Linear,
            ..Default::default()
        };
        // Voice 1: half volume, at the listener (heard at 0.5). It is the
        // oldest, so an order that ignored loudness would pick it.
        core.play(1, tone_clip(48_000, 0.5), Some(DVec3::new(0.5, 0.0, 0.0)), spatial(0.5));
        // Voice 2: full volume, 80 units away (heard at about 0.2).
        core.play(2, tone_clip(48_000, 0.5), Some(DVec3::new(80.0, 0.0, 0.0)), spatial(1.0));
        core.play(3, tone_clip(48_000, 0.5), Some(DVec3::new(0.5, 0.0, 0.0)), spatial(0.4));
        settle(&mut core);
        assert_eq!(drained(&mut core), vec![2], "the far voice is the quietest heard, though the loudest played");
    }

    /// **A newcomer ranking below the whole group is dropped**, and nothing
    /// playing is touched: by priority, and among equals by loudness. An
    /// equal newcomer wins, taking the oldest equal's place.
    #[test]
    fn a_newcomer_below_the_whole_group_is_dropped() {
        let mut core = AudioCore::new(48_000.0, 128);
        core.set_group_limit("water", Some(2));
        core.play(1, tone_clip(48_000, 0.5), None, looped("water", 3, 0.5));
        core.play(2, tone_clip(48_000, 0.5), None, looped("water", 3, 0.5));
        core.play(3, tone_clip(48_000, 0.5), None, looped("water", 2, 1.0));
        assert_eq!(drained(&mut core), vec![3], "a lower-priority newcomer is the one dropped");
        core.play(4, tone_clip(48_000, 0.5), None, looped("water", 3, 0.25));
        assert_eq!(drained(&mut core), vec![4], "an equal-priority, quieter newcomer is dropped");
        settle(&mut core);
        assert_eq!(drained(&mut core), Vec::<VoiceId>::new(), "a dropped newcomer cost a playing voice");
        assert_eq!(core.group_count("water"), 2);
        core.play(5, tone_clip(48_000, 0.5), None, looped("water", 3, 0.5));
        settle(&mut core);
        assert_eq!(drained(&mut core), vec![1], "an equal newcomer takes the oldest equal's place");
    }

    /// **A limit is its group's alone, and no limit is the old behaviour.**
    /// A capped group does not count or steal another group's voices or
    /// ungrouped ones; a group with no cap, or a cap lifted, plays everything.
    #[test]
    fn a_limit_touches_only_its_own_group() {
        let mut core = AudioCore::new(48_000.0, 128);
        core.set_group_limit("water", Some(1));
        core.play(1, tone_clip(48_000, 0.5), None, looped("", 0, 1.0));
        core.play(2, tone_clip(48_000, 0.5), None, looped("steps", -5, 0.1));
        core.play(3, tone_clip(48_000, 0.5), None, looped("steps", -5, 0.1));
        core.play(4, tone_clip(48_000, 0.5), None, looped("water", 0, 1.0));
        settle(&mut core);
        assert_eq!(drained(&mut core), Vec::<VoiceId>::new(), "a voice outside the capped group was stolen");
        assert_eq!((core.group_count("water"), core.group_count("steps"), core.group_count("nope")), (1, 2, 0));
        let mut counts = Vec::new();
        core.group_counts(&mut counts);
        assert_eq!(counts, vec![1, 2], "water, then steps: the order they were named");

        core.set_group_limit("water", None);
        core.play(5, tone_clip(48_000, 0.5), None, looped("water", 0, 1.0));
        settle(&mut core);
        assert_eq!(core.group_count("water"), 2, "a lifted cap still held");
        assert_eq!(drained(&mut core), Vec::<VoiceId>::new());
    }

    /// **Lowering a cap below what is playing fades the extras out**, lowest
    /// rank first; and a cap of zero plays nothing.
    #[test]
    fn lowering_a_limit_fades_out_the_lowest_ranked_extras() {
        let mut core = AudioCore::new(48_000.0, 128);
        for (id, priority) in [(1, 4), (2, 1), (3, 3), (4, 2)] {
            core.play(id, tone_clip(48_000, 0.5), None, looped("crowd", priority, 1.0));
        }
        core.set_group_limit("crowd", Some(2));
        assert_eq!(core.group_count("crowd"), 2);
        settle(&mut core);
        assert_eq!(drained(&mut core), vec![2, 4]);
        core.set_group_limit("crowd", Some(0));
        core.play(9, tone_clip(48_000, 0.5), None, looped("crowd", 99, 1.0));
        settle(&mut core);
        assert_eq!(drained(&mut core), vec![1, 3, 9]);
        assert_eq!(core.active_voices(), 0);
    }

    /// **A stolen voice fades; it is not cut.** The sample-to-sample step of
    /// the mix across the steal stays far below the tone's own amplitude.
    #[test]
    fn a_stolen_voice_fades_out_without_a_click() {
        let mut core = AudioCore::new(48_000.0, 128);
        core.set_group_limit("one", Some(1));
        // A constant signal, so any step in the output is the gain moving.
        let dc = || Arc::new(Clip { sample_rate: 48_000, channels: 1, samples: vec![0.5; 48_000] });
        core.play(1, dc(), None, looped("one", 0, 1.0));
        let (mut l, mut r) = (vec![0.0f32; 2400], vec![0.0f32; 2400]);
        core.render(&mut l, &mut r);
        let before = *l.last().unwrap();
        assert!(before > 0.4, "the fixture: voice 1 is at full level ({before})");
        // The newcomer outranks it and is silent, so what is heard next is
        // voice 1 leaving.
        core.play(2, dc(), None, looped("one", 1, 0.0));
        let (mut l2, mut r2) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
        core.render(&mut l2, &mut r2);
        let mut prev = before;
        let mut worst = 0.0f32;
        for s in &l2 {
            worst = worst.max((s - prev).abs());
            prev = *s;
        }
        assert!(worst < 0.02, "the steal stepped the output by {worst}");
        assert!(l2[4799].abs() < 1e-3, "the stolen voice never went quiet");
        assert_eq!(drained(&mut core), vec![1]);
    }

    #[test]
    fn looping_voice_keeps_playing() {
        let mut core = AudioCore::new(48_000.0, 128);
        let params = PlayParams { end: EndBehavior::Loop, ..Default::default() };
        core.play(7, tone_clip(48_000, 0.01), None, params);
        let mut l = vec![0.0f32; 9600];
        let mut r = vec![0.0f32; 9600];
        core.render(&mut l, &mut r);
        assert_eq!(core.active_voices(), 1, "looping voice ended");
        assert!(l[9000..].iter().any(|s| s.abs() > 0.01), "loop went silent");
        core.stop(7);
        core.render(&mut l, &mut r);
        assert_eq!(core.active_voices(), 0, "stop did not end the loop");
    }

    #[test]
    fn distance_quiets_spatial_voice() {
        let render_at = |d: f64| {
            let mut core = AudioCore::new(48_000.0, 128);
            core.play(1, tone_clip(48_000, 0.5), Some(DVec3::new(d, 0.0, 0.0)), PlayParams::default());
            let mut l = vec![0.0f32; 9600];
            let mut r = vec![0.0f32; 9600];
            core.render(&mut l, &mut r);
            l.iter().zip(r.iter()).map(|(a, b)| a.abs().max(b.abs())).fold(0.0f32, f32::max)
        };
        let near = render_at(1.0);
        let mid = render_at(25.0);
        let far = render_at(100.0); // past default max_distance (50)
        assert!(near > mid && mid > far, "attenuation not monotonic: {near} {mid} {far}");
        assert!(far < 1e-3, "outside max_distance should be silent, got {far}");
    }

    #[test]
    fn different_sample_rate_clip_keeps_duration() {
        // A 22.05 kHz clip on a 48 kHz engine must still last its real time.
        let mut core = AudioCore::new(48_000.0, 128);
        core.play(1, tone_clip(22_050, 0.1), None, PlayParams::default());
        let mut l = vec![0.0f32; 3600]; // 75 ms
        let mut r = vec![0.0f32; 3600];
        core.render(&mut l, &mut r);
        assert_eq!(core.active_voices(), 1, "clip ended early — resample step wrong");
        let mut l2 = vec![0.0f32; 2400]; // through 125 ms total
        let mut r2 = vec![0.0f32; 2400];
        core.render(&mut l2, &mut r2);
        assert_eq!(core.active_voices(), 0, "clip overran its duration");
    }

    // ---- streamed clips ----------------------------------------------------

    /// Wait until the stream has this many frames decoded and waiting (or
    /// has ended), so a test renders against a decoder that is keeping up,
    /// as a real one does at real time.
    #[cfg(feature = "backend")]
    fn topped_up(s: &ClipStream, frames: usize) {
        let t = std::time::Instant::now();
        while s.buffered_frames() < frames && !s.is_ended() {
            assert!(t.elapsed() < std::time::Duration::from_secs(10), "the decoder stalled");
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }

    /// Render `secs` of a core in blocks no bigger than the stream keeps
    /// ahead, topping up between them.
    #[cfg(feature = "backend")]
    fn render_streamed(core: &mut AudioCore, streams: &[&ClipStream], frames: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * 2);
        let (mut l, mut r) = (vec![0.0f32; 1024], vec![0.0f32; 1024]);
        while out.len() < frames * 2 {
            for s in streams {
                if !s.is_closed() {
                    topped_up(s, 4096.min(s.pass_frames().unwrap_or(4096) as usize));
                }
            }
            core.render(&mut l, &mut r);
            out.extend(l.iter().zip(&r).flat_map(|(a, b)| [*a, *b]));
        }
        out.truncate(frames * 2);
        out
    }

    /// **A streamed voice mixes exactly what the same clip decoded whole
    /// does**: through the resampler, the gain smoother, the loop point and
    /// the end. Two cores, one playing each, render the same samples, and the
    /// playheads read the same place.
    #[cfg(feature = "backend")]
    #[test]
    fn a_streamed_voice_mixes_exactly_what_the_decoded_clip_does() {
        use crate::decode::{load, load_clip, open_stream, LoadMode, Loaded};
        let path = std::env::temp_dir().join(format!("floptle-voice-stream-{}.wav", std::process::id()));
        // Whole seconds plus an odd frame, so the seam is not on a block edge.
        let n = 48_000 + 77;
        let v: Vec<i16> = (0..n).flat_map(|i| [((i * 31) % 20_000) as i16 - 10_000, ((i * 17) % 9_000) as i16]).collect();
        crate::decode::tests::write_wav_ch(&path, 48_000, 2, &v);
        let Loaded::Stream(info) = load(&path, LoadMode::Stream).unwrap() else { panic!("not a stream") };
        let clip: ClipRef = std::sync::Arc::new(load_clip(&path).unwrap());
        for (looping, pitch, rate) in [(true, 1.0, 48_000.0), (false, 1.0, 48_000.0), (false, 1.0, 44_100.0), (true, 0.75, 48_000.0)] {
            let params = PlayParams {
                end: if looping { EndBehavior::Loop } else { EndBehavior::Stop },
                pitch,
                mode: SpatialMode::Flat,
                ..Default::default()
            };
            let mut a = AudioCore::new(rate, 128);
            a.play(1, clip.clone(), None, params.clone());
            // Whole 1024-frame blocks, the size the streamed core renders in.
            let frames = if looping { 1024 * 117 } else { 1024 * 51 };
            let (mut l, mut r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
            a.render(&mut l, &mut r);
            let want: Vec<f32> = l.iter().zip(&r).flat_map(|(x, y)| [*x, *y]).collect();

            let s = open_stream(&info, 0.0, looping).unwrap();
            topped_up(&s, 4096);
            let mut b = AudioCore::new(rate, 128);
            b.play_streamed(1, std::sync::Arc::clone(&s), None, params.clone());
            let got = render_streamed(&mut b, &[&s], frames);
            // Looping at a pitch that is not 1 drifts by rounding once the
            // decoded clip's playhead wraps and the stream's carries on, so
            // that case is held to "inaudibly close" rather than identical.
            let tol = if pitch != 1.0 { 1e-4 } else { 0.0 };
            assert_eq!(got.len(), want.len());
            let worst = got.iter().zip(&want).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
            assert!(worst <= tol, "loop {looping}, pitch {pitch}, rate {rate}: off by {worst}");
            assert_eq!(s.starved(), 0, "the test let the decoder fall behind");
            if looping {
                let (pa, pb) = (a.status(1).unwrap().position_secs, b.status(1).unwrap().position_secs);
                assert!((pa - pb).abs() < 1e-3, "pitch {pitch}: playheads: clip {pa} vs stream {pb}");
            } else {
                assert_eq!(b.active_voices(), 0, "the streamed voice outlived its end");
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    // ---- fades -------------------------------------------------------------

    /// A looping constant: what is heard is exactly the gain on it.
    fn dc() -> ClipRef {
        Arc::new(Clip { sample_rate: 48_000, channels: 1, samples: vec![0.5; 4800] })
    }

    /// The left output of a looped DC voice with `then` applied to it after
    /// it starts, divided by the same voice untouched: the fade's own gain,
    /// sample by sample.
    fn fade_gain(frames: usize, then: impl Fn(&mut AudioCore)) -> (Vec<f32>, AudioCore) {
        let loop_flat = PlayParams { end: EndBehavior::Loop, mode: SpatialMode::Flat, ..Default::default() };
        let mut plain = AudioCore::new(48_000.0, 128);
        plain.play(1, dc(), None, loop_flat.clone());
        let mut faded = AudioCore::new(48_000.0, 128);
        faded.play(1, dc(), None, loop_flat);
        then(&mut faded);
        let (mut l0, mut r0) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        let (mut l1, mut r1) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        plain.render(&mut l0, &mut r0);
        faded.render(&mut l1, &mut r1);
        (l1.iter().zip(&l0).map(|(f, p)| if p.abs() > 1e-6 { f / p } else { 0.0 }).collect(), faded)
    }

    /// **A fade in rises over the time asked, on the curve asked.** Half a
    /// second, equal-power: a quarter sine from silence to full. The same
    /// fade linear is a straight line.
    #[test]
    fn a_fade_in_rises_over_its_time_on_its_curve() {
        for curve in [FadeCurve::EqualPower, FadeCurve::Linear] {
            let (g, _) = fade_gain(36_000, |c| c.fade(1, Some(0.0), 1.0, 0.5, curve, false));
            for &k in &[1_000usize, 6_000, 12_000, 18_000, 23_000] {
                let t = k as f32 / 24_000.0;
                let want = match curve {
                    FadeCurve::EqualPower => (t * std::f32::consts::FRAC_PI_2).sin(),
                    FadeCurve::Linear => t,
                };
                assert!((g[k] - want).abs() < 0.01, "{curve:?} at {t:.3} of the fade: {} vs {want}", g[k]);
            }
            assert!(g[24_100..].iter().all(|x| (x - 1.0).abs() < 1e-4), "{curve:?}: not at full after the fade");
            assert!(g[100] < 0.01, "{curve:?}: the fade in did not start from silence");
        }
    }

    /// **A fade out with a stop ramps down over its time, then ends the
    /// voice** — not before (the tail is heard), and not long after.
    #[test]
    fn a_fade_out_that_stops_ramps_down_then_ends_the_voice() {
        let (g, mut core) = fade_gain(4_800, |c| c.fade(1, None, 0.0, 0.25, FadeCurve::EqualPower, true));
        let want = |k: usize| (k as f32 / 12_000.0 * std::f32::consts::FRAC_PI_2).cos();
        for &k in &[200usize, 3_000, 4_700] {
            assert!((g[k] - want(k)).abs() < 0.01, "at sample {k}: {} vs {}", g[k], want(k));
        }
        assert_eq!(core.active_voices(), 1, "ended before its fade had");
        let (mut l, mut r) = (vec![0.0f32; 7_424], vec![0.0f32; 7_424]);
        core.render(&mut l, &mut r);
        assert!(l[6_000] > 0.0, "the tail of the fade is silent");
        // On time to the sample: 12 000 samples in, nothing is left.
        let end = 12_000 - 4_800;
        assert!(l[end - 2] > 0.0 && l[end - 1..].iter().all(|s| s.abs() < 1e-6), "the fade did not end on its last sample: {:?}", &l[end - 2..end + 4]);
        let mut l = vec![0.0f32; 256];
        let mut r = l.clone();
        core.render(&mut l, &mut r);
        assert_eq!(core.active_voices(), 0, "still playing after its fade out");
        assert_eq!(drained(&mut core), vec![1]);
    }

    /// **A crossfade holds the loudness steady**: one voice fading out under
    /// one fading in, equal-power, keeps their powers summing to one the
    /// whole way; linear keeps their amplitudes summing to one.
    #[test]
    fn a_crossfade_keeps_the_sum_at_unity() {
        for curve in [FadeCurve::EqualPower, FadeCurve::Linear] {
            let (out, _) = fade_gain(48_000, |c| c.fade(1, None, 0.0, 1.0, curve, true));
            let (inn, _) = fade_gain(48_000, |c| c.fade(1, Some(0.0), 1.0, 1.0, curve, false));
            for k in (300..48_000).step_by(997) {
                let sum = match curve {
                    FadeCurve::EqualPower => out[k] * out[k] + inn[k] * inn[k],
                    FadeCurve::Linear => out[k] + inn[k],
                };
                assert!((sum - 1.0).abs() < 0.01, "{curve:?} at {k}: {sum}");
            }
        }
    }

    /// **A paused voice holds its fade**, and picks it up from there.
    #[test]
    fn a_paused_voice_holds_its_fade() {
        let mut core = AudioCore::new(48_000.0, 128);
        core.play(1, dc(), None, PlayParams { end: EndBehavior::Loop, mode: SpatialMode::Flat, ..Default::default() });
        core.fade(1, Some(0.0), 1.0, 1.0, FadeCurve::Linear, false);
        let (mut l, mut r) = (vec![0.0f32; 12_000], vec![0.0f32; 12_000]);
        core.render(&mut l, &mut r);
        core.set_paused(1, true);
        core.render(&mut l, &mut r);
        core.set_paused(1, false);
        let g = core.voices[0].fade.gain();
        assert!((g - 0.25).abs() < 0.01, "the fade moved while paused: {g}");
    }
}
