//! Editor-side audio glue: the clip cache, play-mode voices for `AudioSource`
//! components, script one-shots (`audio.play`), and the runtime mixer overlay.
//!
//! The pure engine lives in `floptle-audio`; this module connects it to the
//! live editor world — the same layering as [`crate::vfx`]. One field on
//! `Editor`; works identically in editor Play and exported (`--play`) builds.
//!
//! A clip is decoded off the frame ([`crate::audio_clips`]), so a sound asked
//! for before its clip is in is held as [`Waiting`] and started by
//! [`AudioSystem::pump`] once it is. Until then it reads as playing, from
//! position zero, with `sound:isLoading()` true.
//!
//! A long clip streams instead ([`Playable::Stream`]): every voice on it gets
//! its own decoder thread, opened at the place the sound starts from, so a
//! track resumed at 3:20 is read from 3:20 rather than decoded from the top.

use std::collections::HashMap;
use std::path::Path;

use floptle_audio::{
    AudioEngine, AudioSource, EndBehavior, LoadMode, Listener, MixerDesc, PlayParams, SpatialMode,
    VoiceId,
};
use floptle_core::math::DVec3;
use floptle_core::{Entity, World};
use floptle_script::{AudioAt, AudioCmd, AudioInfo, AudioPlayState, PlayStart, StopFade};

use crate::audio_clips::{ClipCache, ClipState, Playable};

/// A sound that has been asked for and whose clip is still decoding. What a
/// script does to it in the meantime is kept here and applied when it
/// starts.
#[derive(Clone, Debug, Default)]
struct Waiting {
    clip: String,
    /// Decoded whole, streamed, or by its length.
    mode: LoadMode,
    /// Where it plays, for a sound placed at a point (`audio.play(clip, x, y, z)`).
    emitter: Option<DVec3>,
    paused: bool,
    seek: Option<f32>,
}

impl Waiting {
    fn state(&self) -> AudioPlayState {
        AudioPlayState {
            playing: true,
            paused: self.paused,
            position: self.seek.unwrap_or(0.0) as f64,
            loading: true,
            audible: 0.0,
        }
    }
}

/// A script one-shot (`audio.play`), keyed by its script-side handle.
struct ScriptSound {
    /// `Ok` once it is mixing; `Err` while its clip decodes.
    voice: Result<VoiceId, Waiting>,
    /// Node this sound follows (`audio.play(clip, node, …)`).
    follow: Option<Entity>,
    /// Live copy of the voice's params (updated by `sound:setVolume` etc.).
    params: PlayParams,
    /// How it starts: its fade in, and the sound a crossfade takes over from.
    start: PlayStart,
}

impl ScriptSound {
    fn live(&self) -> Option<VoiceId> {
        self.voice.as_ref().ok().copied()
    }
}

/// Everything audio the editor owns. One field on `Editor`.
#[derive(Default)]
pub struct AudioSystem {
    engine: Option<AudioEngine>,
    /// The device failed to open (headless / no output) — don't retry every frame.
    engine_failed: bool,
    /// Decoded clips by project-relative path.
    clips: ClipCache,
    /// Live play-mode voices per `AudioSource` entity.
    source_voices: HashMap<Entity, VoiceId>,
    /// `AudioSource`s told to play whose clip is still decoding.
    source_waiting: HashMap<Entity, Waiting>,
    /// Last-synced component per entity, for change detection during Play.
    source_cache: HashMap<Entity, AudioSource>,
    /// Script one-shots by script handle.
    sounds: HashMap<u32, ScriptSound>,
    /// Asset-browser preview voice (outside Play).
    preview: Option<VoiceId>,
    /// The file an audition is waiting on.
    preview_waiting: Option<String>,
    /// The play session's live mixer (project mixer + Lua tweaks); reverts on Stop.
    pub runtime_mixer: Option<MixerDesc>,
    /// What scripts changed on the mixer this play session, by track.
    ///
    /// Laid back over the project mixer every time a scene loads, so a
    /// Settings screen sets a bus's volume once and it holds: each `scene.load`
    /// used to rebuild the mixer from the project's and drop it. Cleared only
    /// when Play stops.
    session_edits: std::collections::BTreeMap<String, TrackEdits>,
    /// Tracks a sound was sent to that the mixer does not have, said once.
    missing_tracks: std::collections::HashSet<String>,
    /// What to say in the Console, drained by [`Self::take_warnings`].
    warnings: Vec<String>,
}

/// One track's script changes, each `None` until a script sets it.
#[derive(Clone, Debug, Default)]
struct TrackEdits {
    gain_db: Option<f32>,
    pan: Option<f32>,
    muted: Option<bool>,
    soloed: Option<bool>,
    lowpass: Option<f32>,
    /// Effect slot → bypassed.
    bypass: std::collections::BTreeMap<usize, bool>,
}

impl TrackEdits {
    fn apply(&self, t: &mut floptle_audio::TrackDesc) {
        if let Some(v) = self.gain_db {
            t.gain_db = v;
        }
        if let Some(v) = self.pan {
            t.pan = v;
        }
        if let Some(v) = self.muted {
            t.muted = v;
        }
        if let Some(v) = self.soloed {
            t.soloed = v;
        }
        if let Some(v) = self.lowpass {
            t.lowpass = v;
        }
        for (&slot, &on) in &self.bypass {
            if let Some(fx) = t.effects.get_mut(slot) {
                fx.bypass = on;
            }
        }
    }
}

impl AudioSystem {
    /// Voices this frame is mixing: every `AudioSource` node playing, plus every
    /// script one-shot still running.
    ///
    /// The preview voice is excluded — it only exists outside Play,
    /// and a number a game reads to check its own budget should not count the
    /// editor auditioning a file. A sound still waiting for its clip is not
    /// mixing yet, so it is not counted either.
    /// Let go of everything the given nodes were playing: their AudioSource
    /// voices and the script sounds following them. For nodes leaving
    /// mid-play (`scene.unload`) without stopping every other sound.
    pub fn forget_entities(&mut self, gone: &std::collections::HashSet<Entity>) {
        let mut stop: Vec<VoiceId> = Vec::new();
        self.source_voices.retain(|e, v| {
            let keep = !gone.contains(e);
            if !keep {
                stop.push(*v);
            }
            keep
        });
        self.source_waiting.retain(|e, _| !gone.contains(e));
        self.source_cache.retain(|e, _| !gone.contains(e));
        self.sounds.retain(|_, s| {
            let keep = !s.follow.is_some_and(|f| gone.contains(&f));
            if !keep && let Some(v) = s.live() {
                stop.push(v);
            }
            keep
        });
        if let Some(eng) = self.engine() {
            for v in stop {
                eng.stop(v);
            }
        }
    }

    pub fn live_voices(&self) -> usize {
        self.source_voices.len() + self.sounds.values().filter(|s| s.live().is_some()).count()
    }

    /// The engine handle, opening the output device on first use. `None` on
    /// machines with no audio output — every caller degrades to silence.
    pub fn engine(&mut self) -> Option<&mut AudioEngine> {
        if self.engine.is_none() && !self.engine_failed {
            match AudioEngine::new() {
                Ok(e) => self.engine = Some(e),
                Err(err) => {
                    log::warn!("audio disabled: {err}");
                    self.engine_failed = true;
                }
            }
        }
        self.engine.as_mut()
    }

    /// Start decoding clips a script will want soon (`audio.preload`), and
    /// keep them until their first play. Nothing is decoded on a host with
    /// no output, where nothing would ever play them.
    pub fn preload(&mut self, root: &Path, key: &str) {
        if self.engine().is_some() {
            self.clips.preload(root, key);
        }
    }

    /// A preloaded clip: `Some(true)` in, `Some(false)` failed, `None` still
    /// decoding. A host with no output answers "in" — there is nothing to wait
    /// for, and a game waiting on a preload must run there the same as
    /// anywhere.
    pub fn clip_status(&mut self, key: &str) -> Option<bool> {
        if self.engine().is_none() { Some(true) } else { self.clips.status(key) }
    }

    /// Push a mixer graph to the engine (editor preview + play mode).
    pub fn apply_mixer(&mut self, desc: &MixerDesc) {
        if let Some(eng) = self.engine() {
            eng.set_mixer(desc);
        }
    }

    /// World position of an entity (its transform composed through parents).
    fn world_pos(world: &World, e: Entity) -> DVec3 {
        floptle_core::world_transform(world, e).translation
    }

    /// Play (or restart) the voice for an `AudioSource` component — now if its
    /// clip is in, else as soon as it is.
    fn source_play(&mut self, world: &World, root: &Path, e: Entity) {
        let Some(src) = world.get::<AudioSource>(e) else { return };
        if src.clip.is_empty() || self.engine().is_none() {
            return;
        }
        let key = src.clip.clone();
        if let Some(old) = self.source_voices.remove(&e)
            && let Some(eng) = self.engine()
        {
            eng.stop(old);
        }
        self.source_cache.remove(&e);
        match self.clips.get(root, &key) {
            ClipState::Ready(clip) => {
                self.source_waiting.remove(&e);
                self.source_start(world, e, clip, Waiting::default());
            }
            ClipState::Loading => {
                self.source_waiting.insert(e, Waiting { clip: key, ..Default::default() });
            }
            ClipState::Failed => {
                self.source_waiting.remove(&e);
            }
        }
    }

    fn source_start(&mut self, world: &World, e: Entity, clip: Playable, w: Waiting) {
        let Some(src) = world.get::<AudioSource>(e).cloned() else { return };
        self.note_track(&src.params.track);
        let pos = Self::world_pos(world, e);
        let Some(id) = self.start_voice(clip, Some(pos), src.params.clone(), &w) else { return };
        self.source_voices.insert(e, id);
        self.source_cache.insert(e, src);
    }

    /// Start a voice on a clip, decoded or streamed, from where a waiting
    /// sound was left: its seek and its pause. A stream is opened at its
    /// seek, so it starts there instead of starting and then seeking.
    fn start_voice(&mut self, clip: Playable, emitter: Option<DVec3>, params: PlayParams, w: &Waiting) -> Option<VoiceId> {
        let eng = self.engine()?;
        let id = match clip {
            Playable::Clip(clip) => {
                let id = eng.play(clip, emitter, params);
                if let Some(secs) = w.seek {
                    eng.seek(id, secs);
                }
                id
            }
            Playable::Stream(info) => {
                let looping = params.end == EndBehavior::Loop;
                match floptle_audio::open_stream(&info, w.seek.unwrap_or(0.0), looping) {
                    Ok(stream) => eng.play_streamed(stream, emitter, params),
                    Err(e) => {
                        log::warn!("audio: {e}");
                        return None;
                    }
                }
            }
        };
        if w.paused {
            eng.set_paused(id, true);
        }
        Some(id)
    }

    /// Start a script sound whose clip is in, and the fades its start asked
    /// for: its own fade in, and the fade out of the sound a crossfade takes
    /// over from, begun on the same block so the two meet.
    fn begin_sound(&mut self, h: u32, clip: Playable, emitter: Option<DVec3>, w: Waiting) {
        let Some((params, start)) = self.sounds.get(&h).map(|s| (s.params.clone(), s.start.clone())) else { return };
        let Some(id) = self.start_voice(clip, emitter, params, &w) else {
            self.sounds.remove(&h);
            self.hand_over(&start);
            return;
        };
        if let Some(s) = self.sounds.get_mut(&h) {
            s.voice = Ok(id);
        }
        if let Some(secs) = start.fade_in.filter(|s| *s > 0.0)
            && let Some(eng) = self.engine()
        {
            eng.fade(id, Some(0.0), 1.0, secs, start.fade_curve, false);
        }
        self.hand_over(&start);
    }

    /// The sound a crossfade takes over from fades out now. Also when the
    /// new one could not start: the script asked for the old one to go.
    fn hand_over(&mut self, start: &PlayStart) {
        if let Some(old) = start.replaces {
            let fade = start.fade_in.map(|secs| StopFade { secs, curve: start.fade_curve });
            self.stop_sound(old, fade);
        }
    }

    /// `sound:stop`: a declick, or a fade out that ends it. A sound still
    /// waiting for its clip never started, so it is simply let go.
    fn stop_sound(&mut self, handle: u32, fade: Option<StopFade>) {
        match self.sounds.get(&handle).map(|s| s.live()) {
            Some(Some(v)) => {
                if let Some(eng) = self.engine() {
                    match fade {
                        Some(f) if f.secs > 0.0 => eng.fade(v, None, 0.0, f.secs, f.curve, true),
                        _ => eng.stop(v),
                    }
                }
            }
            Some(None) => {
                self.sounds.remove(&handle);
            }
            None => {}
        }
    }

    /// Start every sound whose clip has come in since the last frame, let go
    /// of ones whose clip could not be decoded, and trim idle clips. Once a
    /// frame, in Play and out of it (an audition waits here too).
    pub fn pump(&mut self, world: &World, root: &Path) {
        let waiting = !self.source_waiting.is_empty()
            || self.preview_waiting.is_some()
            || self.sounds.values().any(|s| s.voice.is_err());
        if waiting || self.clips.is_loading() {
            self.clips.receive();
            self.start_arrived(world, root);
        }
        // After the starts: a clip that just came in is held by its voice now,
        // and one bigger than the whole budget is not dropped on arrival.
        self.clips.evict();
    }

    fn start_arrived(&mut self, world: &World, root: &Path) {
        // ---- script one-shots ------------------------------------------------
        let handles: Vec<u32> =
            self.sounds.iter().filter(|(_, s)| s.voice.is_err()).map(|(h, _)| *h).collect();
        for h in handles {
            let Some(Err(w)) = self.sounds.get(&h).map(|s| s.voice.clone()) else { continue };
            match self.clips.peek(&w.clip, w.mode) {
                ClipState::Loading => {}
                ClipState::Failed => {
                    if let Some(s) = self.sounds.remove(&h) {
                        self.hand_over(&s.start);
                    }
                }
                ClipState::Ready(clip) => {
                    let follow = self.sounds[&h].follow;
                    let emitter = match follow {
                        Some(f) => Some(Self::world_pos(world, f)),
                        None => w.emitter,
                    };
                    self.begin_sound(h, clip, emitter, w);
                }
            }
        }

        // ---- AudioSource components ------------------------------------------
        let ents: Vec<Entity> = self.source_waiting.keys().copied().collect();
        for e in ents {
            let Some(src) = world.get::<AudioSource>(e) else {
                self.source_waiting.remove(&e);
                continue;
            };
            let w = self.source_waiting[&e].clone();
            if src.clip != w.clip {
                // Given another clip while this one decoded: wait for that one.
                let key = src.clip.clone();
                self.source_waiting.remove(&e);
                if !key.is_empty() {
                    match self.clips.get(root, &key) {
                        ClipState::Ready(clip) => self.source_start(world, e, clip, w),
                        ClipState::Loading => {
                            self.source_waiting.insert(e, Waiting { clip: key, ..w });
                        }
                        ClipState::Failed => {}
                    }
                }
                continue;
            }
            match self.clips.peek(&w.clip, LoadMode::Auto) {
                ClipState::Loading => {}
                ClipState::Failed => {
                    self.source_waiting.remove(&e);
                }
                ClipState::Ready(clip) => {
                    self.source_waiting.remove(&e);
                    self.source_start(world, e, clip, w);
                }
            }
        }

        // ---- the Assets browser's audition -----------------------------------
        if let Some(key) = self.preview_waiting.clone() {
            match self.clips.peek(&key, LoadMode::Auto) {
                ClipState::Loading => {}
                ClipState::Failed => self.preview_waiting = None,
                ClipState::Ready(clip) => {
                    self.preview_waiting = None;
                    self.preview_start(clip);
                }
            }
        }
    }

    /// The play session's mixer: `mixer` with this session's script changes
    /// laid over it.
    pub fn set_runtime_mixer(&mut self, mixer: &MixerDesc) {
        let mut m = mixer.clone();
        for (name, edits) in &self.session_edits {
            let t = if name == floptle_audio::MASTER { Some(&mut m.master) } else { m.track_mut(name) };
            if let Some(t) = t {
                edits.apply(t);
            }
        }
        self.apply_mixer(&m);
        self.runtime_mixer = Some(m);
    }

    /// Forget this session's script changes to the mixer — Play stopped.
    pub fn end_session(&mut self) {
        self.session_edits.clear();
        self.missing_tracks.clear();
    }

    /// What the Console should hear about audio this frame.
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    /// A sound is going to `track`: say so, once, when the mixer has no such
    /// track — it plays through Master instead, and nothing else would tell.
    fn note_track(&mut self, track: &str) {
        let Some(m) = self.runtime_mixer.as_ref() else { return };
        if track.is_empty() || track == floptle_audio::MASTER || m.track(track).is_some() {
            return;
        }
        if self.missing_tracks.insert(track.to_string()) {
            let have: Vec<&str> = m.tracks.iter().map(|t| t.name.as_str()).collect();
            self.warnings.push(format!(
                "audio: a sound was sent to the track \"{track}\", which the mixer does not have, so it plays \
                 through Master. The tracks are: Master{}{}",
                if have.is_empty() { "" } else { ", " },
                have.join(", ")
            ));
        }
    }

    /// Play-mode start: apply the project mixer and fire play-on-start sources.
    pub fn start_play(&mut self, world: &World, root: &Path, mixer: &MixerDesc) {
        self.stop_preview();
        self.set_runtime_mixer(mixer);
        let starters: Vec<Entity> = world
            .query::<AudioSource>()
            .filter(|(_, s)| s.play_on_start && !s.clip.is_empty())
            .map(|(e, _)| e)
            .collect();
        for e in starters {
            self.source_play(world, root, e);
        }
    }

    /// Fire the play-on-start sources among `ents` (an additive layer's
    /// nodes), leaving every voice already playing as it is and the mixer as
    /// the scene set it.
    pub fn start_sources(&mut self, world: &World, root: &Path, ents: &[Entity]) {
        for &e in ents {
            if world.get::<AudioSource>(e).is_some_and(|s| s.play_on_start && !s.clip.is_empty()) {
                self.source_play(world, root, e);
            }
        }
    }

    /// Play-mode stop: silence everything, clear session state, restore the
    /// saved project mixer for editor-side previews. A clip still decoding
    /// carries on and lands in the cache; nothing waits on it any more.
    pub fn stop_play(&mut self, project_mixer: &MixerDesc) {
        if let Some(eng) = self.engine() {
            eng.reset();
            eng.drain_finished();
        }
        self.source_voices.clear();
        self.source_waiting.clear();
        self.source_cache.clear();
        self.sounds.clear();
        self.runtime_mixer = None;
        self.apply_mixer(project_mixer);
    }

    /// Per-frame play-mode tick: clips that came in, listener, source sync,
    /// follow updates, finished-voice reaping. Returns nodes to despawn
    /// (`EndBehavior::Destroy`).
    pub fn advance(&mut self, world: &World, root: &Path, listener: Listener) -> Vec<Entity> {
        if self.engine.is_none() {
            return Vec::new();
        }
        self.pump(world, root);
        if let Some(eng) = self.engine() {
            eng.set_listener(listener);
        }

        // ---- sync AudioSource components -> voices --------------------------
        let live: Vec<(Entity, AudioSource, DVec3)> = world
            .query::<AudioSource>()
            .map(|(e, s)| (e, s.clone(), Self::world_pos(world, e)))
            .collect();
        for (e, src, pos) in &live {
            let Some(&voice) = self.source_voices.get(e) else { continue };
            match self.source_cache.get(e) {
                Some(prev) if prev.clip != src.clip => {
                    // Clip swapped mid-play: restart on the new clip.
                    self.source_play(world, root, *e);
                    continue;
                }
                Some(prev) if prev.params != src.params => {
                    if let Some(eng) = self.engine() {
                        eng.update_params(voice, src.params.clone());
                    }
                    self.source_cache.insert(*e, src.clone());
                }
                _ => {}
            }
            if let Some(eng) = self.engine() {
                eng.move_voice(voice, *pos);
            }
        }
        // Sources whose entity vanished (node deleted mid-play).
        let gone: Vec<Entity> =
            self.source_voices.keys().filter(|e| world.get::<AudioSource>(**e).is_none()).copied().collect();
        for e in gone {
            if let Some(v) = self.source_voices.remove(&e)
                && let Some(eng) = self.engine()
            {
                eng.stop(v);
            }
            self.source_cache.remove(&e);
        }

        // ---- follow script one-shots ----------------------------------------
        let mut orphaned: Vec<u32> = Vec::new();
        let moves: Vec<(Option<VoiceId>, Option<DVec3>, u32)> = self
            .sounds
            .iter()
            .filter_map(|(h, s)| {
                let f = s.follow?;
                if world.get::<floptle_core::Transform>(f).is_some() {
                    Some((s.live(), Some(Self::world_pos(world, f)), *h))
                } else {
                    Some((s.live(), None, *h))
                }
            })
            .collect();
        for (voice, pos, handle) in moves {
            match (voice, pos) {
                (Some(voice), Some(p)) => {
                    if let Some(eng) = self.engine() {
                        eng.move_voice(voice, p);
                    }
                }
                // Still waiting: it picks the node's position up when it starts.
                (None, Some(_)) => {}
                (Some(voice), None) => {
                    // Followed node despawned: fade the sound out too.
                    if let Some(eng) = self.engine() {
                        eng.stop(voice);
                    }
                    orphaned.push(handle);
                }
                // Its node went before it ever started: it never will.
                (None, None) => {
                    self.sounds.remove(&handle);
                }
            }
        }
        for h in orphaned {
            if let Some(s) = self.sounds.get_mut(&h) {
                s.follow = None;
            }
        }

        // ---- reap finished voices --------------------------------------------
        let finished = self.engine().map(|e| e.drain_finished()).unwrap_or_default();
        let mut despawn = Vec::new();
        for id in finished {
            if let Some((&e, _)) = self.source_voices.iter().find(|(_, v)| **v == id) {
                let destroy = self
                    .source_cache
                    .get(&e)
                    .is_some_and(|s| s.params.end == EndBehavior::Destroy);
                self.source_voices.remove(&e);
                self.source_cache.remove(&e);
                if destroy {
                    despawn.push(e);
                }
            }
            if let Some((&h, _)) = self.sounds.iter().find(|(_, s)| s.live() == Some(id)) {
                let s = self.sounds.remove(&h).expect("just found");
                if s.params.end == EndBehavior::Destroy
                    && let Some(f) = s.follow
                {
                    despawn.push(f);
                }
            }
            if self.preview == Some(id) {
                self.preview = None;
            }
        }
        despawn
    }

    /// Apply the audio commands scripts queued this frame. `runtime` is the
    /// play session's live mixer desc (Lua track tweaks land there).
    pub fn apply_script_commands(&mut self, world: &World, root: &Path, cmds: Vec<AudioCmd>) {
        let mut mixer_dirty = false;
        for cmd in cmds {
            match cmd {
                AudioCmd::Play { handle, clip, at, params, start } => {
                    self.note_track(&params.track);
                    // Checked before the clip: a host with no output (a
                    // dedicated server) has no reason to decode a thing.
                    if self.engine().is_none() {
                        continue;
                    }
                    let mut params = *params;
                    let (emitter, follow) = match at {
                        AudioAt::Flat => {
                            params.mode = SpatialMode::Flat;
                            (None, None)
                        }
                        AudioAt::Pos(p) => (Some(DVec3::from_array(p)), None),
                        AudioAt::Node(idx) => {
                            match world.entity_with::<floptle_core::Transform>(idx) {
                                Some(e) => (Some(Self::world_pos(world, e)), Some(e)),
                                None => (None, None),
                            }
                        }
                    };
                    let mode = match start.stream {
                        None => LoadMode::Auto,
                        Some(true) => LoadMode::Stream,
                        Some(false) => LoadMode::Full,
                    };
                    let state = self.clips.get_as(root, &clip, mode);
                    let waiting = Waiting { clip, mode, emitter, ..Default::default() };
                    let start = *start;
                    match state {
                        ClipState::Failed => self.hand_over(&start),
                        ClipState::Loading => {
                            self.sounds.insert(handle, ScriptSound { voice: Err(waiting), follow, params, start });
                        }
                        ClipState::Ready(clip) => {
                            self.sounds.insert(handle, ScriptSound { voice: Err(waiting.clone()), follow, params, start });
                            self.begin_sound(handle, clip, emitter, waiting);
                        }
                    }
                }
                AudioCmd::Stop { handle, fade } => self.stop_sound(handle, fade),
                AudioCmd::Pause { handle, paused } => {
                    let Some(s) = self.sounds.get_mut(&handle) else { continue };
                    match &mut s.voice {
                        Ok(v) => {
                            let v = *v;
                            if let Some(eng) = self.engine() {
                                eng.set_paused(v, paused);
                            }
                        }
                        Err(w) => w.paused = paused,
                    }
                }
                AudioCmd::SetParam { handle, field, value } => {
                    if let Some(s) = self.sounds.get_mut(&handle) {
                        match field.as_str() {
                            "volume" => s.params.volume = (value as f32).clamp(0.0, 4.0),
                            "pitch" => s.params.pitch = (value as f32).clamp(0.05, 8.0),
                            "pan" => s.params.pan = (value as f32).clamp(-1.0, 1.0),
                            "lowpass" => s.params.lowpass = (value as f32).max(0.0),
                            _ => {}
                        }
                        let (v, p) = (s.live(), s.params.clone());
                        if let Some(v) = v
                            && let Some(eng) = self.engine()
                        {
                            eng.update_params(v, p);
                        }
                    }
                }
                AudioCmd::SetSend { handle, track, level } => {
                    if let Some(s) = self.sounds.get_mut(&handle) {
                        s.params.set_send(&track, level);
                        let (v, p) = (s.live(), s.params.clone());
                        if let Some(v) = v
                            && let Some(eng) = self.engine()
                        {
                            eng.update_params(v, p);
                        }
                    }
                }
                AudioCmd::SetTrack { handle, track } => {
                    self.note_track(&track);
                    if let Some(s) = self.sounds.get_mut(&handle) {
                        s.params.track = track;
                        let (v, p) = (s.live(), s.params.clone());
                        if let Some(v) = v
                            && let Some(eng) = self.engine()
                        {
                            eng.update_params(v, p);
                        }
                    }
                }
                AudioCmd::Move { handle, pos } => {
                    let Some(s) = self.sounds.get_mut(&handle) else { continue };
                    s.follow = None; // manual placement overrides following
                    let pos = DVec3::from_array(pos);
                    match &mut s.voice {
                        Ok(v) => {
                            let v = *v;
                            if let Some(eng) = self.engine() {
                                eng.move_voice(v, pos);
                            }
                        }
                        Err(w) => w.emitter = Some(pos),
                    }
                }
                AudioCmd::Seek { handle, secs } => {
                    let Some(s) = self.sounds.get_mut(&handle) else { continue };
                    match &mut s.voice {
                        Ok(v) => {
                            let v = *v;
                            if let Some(eng) = self.engine() {
                                eng.seek(v, secs as f32);
                            }
                        }
                        Err(w) => w.seek = Some(secs as f32),
                    }
                }
                AudioCmd::StopAll => {
                    if let Some(eng) = self.engine() {
                        eng.stop_all();
                    }
                    self.sounds.retain(|_, s| s.voice.is_ok());
                    self.source_waiting.clear();
                }
                AudioCmd::SourcePlay { ent } => {
                    if let Some(e) = Self::source_entity(world, ent) {
                        self.source_play(world, root, e);
                    }
                }
                AudioCmd::SourceStop { ent } => {
                    if let Some(e) = Self::source_entity(world, ent) {
                        self.source_waiting.remove(&e);
                        if let Some(v) = self.source_voices.remove(&e) {
                            self.source_cache.remove(&e);
                            if let Some(eng) = self.engine() {
                                eng.stop(v);
                            }
                        }
                    }
                }
                AudioCmd::SourcePause { ent, paused } => {
                    let Some(e) = Self::source_entity(world, ent) else { continue };
                    if let Some(w) = self.source_waiting.get_mut(&e) {
                        w.paused = paused;
                    } else if let Some(&v) = self.source_voices.get(&e)
                        && let Some(eng) = self.engine()
                    {
                        eng.set_paused(v, paused);
                    }
                }
                AudioCmd::SourceSetClip { .. } => {
                    // The clip string lands on the component via the flush in
                    // render_frame (it mutates World state) — handled there.
                }
                AudioCmd::SourceSeek { ent, secs } => {
                    let Some(e) = Self::source_entity(world, ent) else { continue };
                    if let Some(w) = self.source_waiting.get_mut(&e) {
                        w.seek = Some(secs as f32);
                    } else if let Some(&v) = self.source_voices.get(&e)
                        && let Some(eng) = self.engine()
                    {
                        eng.seek(v, secs as f32);
                    }
                }
                AudioCmd::TrackVolume { track, db } => {
                    let v = (db as f32).clamp(-80.0, 24.0);
                    mixer_dirty |= self.edit_track(&track, |t| t.gain_db = v, |e| e.gain_db = Some(v));
                }
                AudioCmd::TrackPan { track, pan } => {
                    let v = (pan as f32).clamp(-1.0, 1.0);
                    mixer_dirty |= self.edit_track(&track, |t| t.pan = v, |e| e.pan = Some(v));
                }
                AudioCmd::TrackMuted { track, muted } => {
                    mixer_dirty |= self.edit_track(&track, |t| t.muted = muted, |e| e.muted = Some(muted));
                }
                AudioCmd::TrackSoloed { track, soloed } => {
                    mixer_dirty |= self.edit_track(&track, |t| t.soloed = soloed, |e| e.soloed = Some(soloed));
                }
                AudioCmd::TrackLowpass { track, hz } => {
                    let v = hz.max(0.0) as f32;
                    mixer_dirty |= self.edit_track(&track, |t| t.lowpass = v, |e| e.lowpass = Some(v));
                }
                AudioCmd::GroupLimit { group, max } => {
                    if let Some(eng) = self.engine() {
                        eng.set_group_limit(&group, max.map(|n| n as usize));
                    }
                }
                AudioCmd::Decode { clip } => {
                    // Nothing is read on a host with no output: no sound
                    // will ever play there to need it.
                    if self.engine().is_some() {
                        self.clips.decode(root, &clip);
                    }
                }
                AudioCmd::WorldLowpass { hz } => {
                    if let Some(eng) = self.engine() {
                        eng.set_world_lowpass(hz);
                    }
                }
                AudioCmd::TrackBypass { track, slot, on } => {
                    mixer_dirty |= self.edit_track(
                        &track,
                        |t| {
                            if let Some(fx) = t.effects.get_mut(slot) {
                                fx.bypass = on;
                            }
                        },
                        |e| {
                            e.bypass.insert(slot, on);
                        },
                    );
                }
            }
        }
        if mixer_dirty && let Some(m) = self.runtime_mixer.clone() {
            self.apply_mixer(&m);
        }
    }

    /// Resolve an entity index from a script command to a live AudioSource node.
    fn source_entity(world: &World, idx: u32) -> Option<Entity> {
        world.entity_with::<AudioSource>(idx)
    }

    /// Change a track on the session's mixer and remember the change for the
    /// next scene. False when there is no such track.
    fn edit_track(
        &mut self,
        name: &str,
        now: impl FnOnce(&mut floptle_audio::TrackDesc),
        keep: impl FnOnce(&mut TrackEdits),
    ) -> bool {
        let Some(t) = self.runtime_track(name) else { return false };
        now(t);
        keep(self.session_edits.entry(name.to_string()).or_default());
        true
    }

    /// The play session's live copy of a mixer track ("Master" = the master).
    fn runtime_track(&mut self, name: &str) -> Option<&mut floptle_audio::TrackDesc> {
        let m = self.runtime_mixer.as_mut()?;
        if name == floptle_audio::MASTER {
            return Some(&mut m.master);
        }
        m.track_mut(name)
    }

    /// Build the playback mirror scripts read (`sound:isPlaying()` etc.).
    pub fn script_info(&mut self) -> AudioInfo {
        let mut info = AudioInfo { durations: self.clips.durations(), ..Default::default() };
        if let Some(m) = &self.runtime_mixer {
            info.mixer = true;
            let row = |t: &floptle_audio::TrackDesc, master: bool| floptle_script::TrackInfo {
                name: t.name.clone(),
                gain_db: t.gain_db,
                pan: t.pan,
                muted: t.muted,
                soloed: t.soloed,
                output: (!master).then(|| t.output.clone().unwrap_or_else(|| floptle_audio::MASTER.to_string())),
                lowpass: t.lowpass,
                effects: t.effects.len(),
            };
            info.tracks.push(floptle_script::TrackInfo { name: floptle_audio::MASTER.to_string(), ..row(&m.master, true) });
            info.tracks.extend(m.tracks.iter().map(|t| row(t, false)));
        }
        let mut sounds: Vec<(u32, VoiceId)> = Vec::new();
        for (h, s) in &self.sounds {
            match &s.voice {
                Ok(v) => sounds.push((*h, *v)),
                Err(w) => {
                    info.sounds.insert(*h, w.state());
                }
            }
        }
        for (e, w) in &self.source_waiting {
            info.sources.insert(e.index(), w.state());
        }
        let sources: Vec<(u32, VoiceId)> =
            self.source_voices.iter().map(|(e, v)| (e.index(), *v)).collect();
        if let Some(eng) = self.engine() {
            info.groups = eng.group_counts();
            for (h, v) in sounds {
                if let Some(st) = eng.status(v) {
                    info.sounds.insert(
                        h,
                        AudioPlayState {
                            playing: st.playing,
                            paused: st.paused,
                            position: st.position_secs as f64,
                            loading: false,
                            audible: st.audible as f64,
                        },
                    );
                }
            }
            for (idx, v) in sources {
                if let Some(st) = eng.status(v) {
                    info.sources.insert(
                        idx,
                        AudioPlayState {
                            playing: st.playing,
                            paused: st.paused,
                            position: st.position_secs as f64,
                            loading: false,
                            audible: st.audible as f64,
                        },
                    );
                }
            }
        }
        info
    }

    /// Asset-browser preview: play a clip flat, replacing any prior preview.
    pub fn preview(&mut self, root: &Path, key: &str) {
        self.stop_preview();
        if self.engine().is_none() {
            return;
        }
        match self.clips.get(root, key) {
            ClipState::Ready(clip) => self.preview_start(clip),
            ClipState::Loading => self.preview_waiting = Some(key.to_string()),
            ClipState::Failed => {}
        }
    }

    fn preview_start(&mut self, clip: Playable) {
        let params = PlayParams { mode: SpatialMode::Flat, ..Default::default() };
        self.preview = self.start_voice(clip, None, params, &Waiting::default());
    }

    pub fn stop_preview(&mut self) {
        self.preview_waiting = None;
        if let Some(v) = self.preview.take()
            && let Some(eng) = self.engine()
        {
            eng.stop(v);
        }
    }

    /// Post-fader track meters (master first) for the Mixer tab.
    pub fn meters(&mut self) -> Vec<(String, f32)> {
        self.engine().map(|e| e.meters()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_clips::tests::{fixed, gated, project};
    use crate::audio_clips::IDLE_BUDGET_BYTES;
    use std::time::{Duration, Instant};

    fn system(decode: crate::audio_clips::Decoder) -> AudioSystem {
        AudioSystem {
            engine: Some(AudioEngine::silent()),
            clips: ClipCache::with_decoder(decode, IDLE_BUDGET_BYTES),
            ..Default::default()
        }
    }

    fn play(handle: u32, clip: &str) -> AudioCmd {
        AudioCmd::Play { handle, clip: clip.into(), at: AudioAt::Flat, params: Box::default(), start: Box::default() }
    }

    /// Pump until the sound has a voice, or give up.
    fn until_live(a: &mut AudioSystem, world: &World, root: &Path, handle: u32) {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            a.pump(world, root);
            if a.sounds.get(&handle).is_some_and(|s| s.live().is_some()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("the sound never started");
    }

    /// **A bus volume a script sets holds across `scene.load`**, and Play's
    /// stop forgets it. The first scene's script turns Music down and loads
    /// the second; the second reads the mixer back through `audio.tracks()`
    /// and finds Music where the first left it, not at the project's -6 dB.
    /// `audio.track` answers nil for a track the mixer does not have, and a
    /// sound sent to one is said once in the Console.
    #[test]
    fn a_script_volume_holds_across_a_scene_load() {
        let d = std::env::temp_dir().join(format!("floptle-bus-volume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for sub in ["scenes", "scripts"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        std::fs::write(
            d.join("project.ron"),
            "(title: Some(\"t\"), entry_scene: Some(\"scenes/first.ron\"), \
             mixer: (master: (name: \"Master\"), tracks: [(name: \"Music\", gain_db: -6.0), (name: \"SFX\")]))",
        )
        .unwrap();
        let scene = |script: &str| format!("(name: \"s\", nodes: [(name: \"N\", scripts: [(kind: \"{script}\")])])");
        std::fs::write(d.join("scenes/first.ron"), scene("settings")).unwrap();
        std::fs::write(d.join("scenes/second.ron"), scene("reader")).unwrap();
        std::fs::write(
            d.join("scripts/settings.lua"),
            "function start(node)\n  audio.track('Music'):setVolume(-20)\n  audio.track('SFX'):setLowpass(800)\n  \
             scene.load('second')\nend\n",
        )
        .unwrap();
        std::fs::write(
            d.join("scripts/reader.lua"),
            "function update(node, dt)\n  for _, t in ipairs(audio.tracks()) do\n    \
             if t.name == 'Music' then node.x = t.gainDb end\n    if t.name == 'SFX' then node.y = t.lowpass end\n  end\n  \
             node.z = audio.track('Nope') == nil and 1 or 0\n  audio.play('a.wav', { track = 'Nope' })\nend\n",
        )
        .unwrap();
        let mut ed = crate::Editor::default();
        ed.audio.engine = Some(AudioEngine::silent());
        ed.open_project(d.clone());
        ed.toggle_play();
        for _ in 0..6 {
            ed.play_step(1.0 / 60.0, true);
        }
        assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
        let music = |ed: &crate::Editor| ed.audio.runtime_mixer.as_ref().and_then(|m| m.track("Music")).map(|t| t.gain_db);
        assert_eq!(music(&ed), Some(-20.0), "the session's mixer after the load");
        let n = ed.world.query::<floptle_core::Name>().find(|(_, n)| n.0 == "N").map(|(e, _)| e).expect("the second scene's node");
        let read = ed.world.get::<floptle_core::Transform>(n).unwrap().translation;
        assert_eq!((read.x, read.y), (-20.0, 800.0), "what audio.tracks() reads in the second scene");
        assert_eq!(read.z, 1.0, "audio.track answers nil for a track the mixer does not have");
        let said = ed.console.entries.iter().filter(|e| e.msg.contains("\"Nope\", which the mixer does not have")).count();
        assert_eq!(said, 1, "a sound sent to a missing track is said once");
        // Stopping Play forgets it: the next session starts at the project's.
        ed.toggle_play();
        ed.toggle_play();
        assert_eq!(music(&ed), Some(-6.0), "a new session starts from the project mixer");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An `AudioSystem` on an engine that is mixed by hand: the function
    /// renders that many frames, as the output callback would.
    fn offline(decode: crate::audio_clips::Decoder) -> (AudioSystem, impl FnMut(usize)) {
        let (engine, mut render) = AudioEngine::offline(48_000);
        let a = AudioSystem {
            engine: Some(engine),
            clips: ClipCache::with_decoder(decode, IDLE_BUDGET_BYTES),
            ..Default::default()
        };
        (a, move |frames: usize| render(&mut vec![0.0f32; frames * 2]))
    }

    fn play_with(handle: u32, clip: &str, params: PlayParams) -> AudioCmd {
        AudioCmd::Play { handle, clip: clip.into(), at: AudioAt::Flat, params: Box::new(params), start: Box::default() }
    }

    /// **`audio.limit` caps a group in the real mixer, and the count comes
    /// back.** Three looping sounds in a group capped at two, through the
    /// command queue and the engine's own channel: the lowest-priority one
    /// is replaced and its handle ends, `audio.groupCount` reads two, and a
    /// sound outside the group is left alone.
    #[test]
    fn a_group_limit_reaches_the_mixer_and_the_count_comes_back() {
        let root = project("groups", &["splash.ogg"]);
        let world = World::default();
        let (mut a, mut render) = offline(fixed(48_000));
        let grouped = |priority: i32| PlayParams {
            group: "water".into(),
            priority,
            end: EndBehavior::Loop,
            ..Default::default()
        };
        // Decode the clip first, so the three plays reach the mixer in order.
        a.apply_script_commands(&world, &root, vec![play(9, "audio/splash.ogg")]);
        until_live(&mut a, &world, &root, 9);
        a.apply_script_commands(
            &world,
            &root,
            vec![
                AudioCmd::GroupLimit { group: "water".into(), max: Some(2) },
                play_with(1, "audio/splash.ogg", grouped(5)),
                play_with(2, "audio/splash.ogg", grouped(1)),
                play_with(3, "audio/splash.ogg", grouped(3)),
            ],
        );
        render(4800);
        a.advance(&world, &root, Listener::default());
        let info = a.script_info();
        assert_eq!(info.groups, vec![("water".to_string(), 2)], "what audio.groupCount reads");
        assert!(info.sounds.contains_key(&1) && info.sounds.contains_key(&3), "the two that outrank it play on");
        assert!(!info.sounds.contains_key(&2), "the lowest-priority sound was not replaced");
        assert!(info.sounds.contains_key(&9), "a sound outside the group was touched");
    }

    /// **`audio.setWorldLowpass` reaches the real mixer and spares a
    /// listener-space sound.** A 5 kHz tone placed in the world, through the
    /// command queue and the engine's channel, rendered offline: dull under
    /// a 500 Hz medium, untouched when marked `listenerSpace`, and open again
    /// once the medium is cleared.
    #[test]
    fn the_world_lowpass_reaches_the_mixer_and_spares_listener_space() {
        let root = project("medium", &["tone.ogg"]);
        let world = World::default();
        let sine: crate::audio_clips::Decoder = crate::audio_clips::whole(|_: &Path| {
            Ok(floptle_audio::Clip {
                sample_rate: 48_000,
                channels: 1,
                samples: (0..48_000).map(|i| (std::f32::consts::TAU * 5000.0 * i as f32 / 48_000.0).sin() * 0.5).collect(),
            })
        });
        let heard = |medium: f32, listener_space: bool, clear_after: bool| {
            let (engine, mut render) = AudioEngine::offline(48_000);
            let mut a = AudioSystem {
                engine: Some(engine),
                clips: ClipCache::with_decoder(sine.clone(), IDLE_BUDGET_BYTES),
                ..Default::default()
            };
            let params = PlayParams { listener_space, end: EndBehavior::Loop, ..Default::default() };
            a.apply_script_commands(
                &world,
                &root,
                vec![
                    AudioCmd::WorldLowpass { hz: medium },
                    AudioCmd::Play { handle: 1, clip: "audio/tone.ogg".into(), at: AudioAt::Pos([0.0, 0.0, -1.0]), params: Box::new(params), start: Box::default() },
                ],
            );
            until_live(&mut a, &world, &root, 1);
            if clear_after {
                a.apply_script_commands(&world, &root, vec![AudioCmd::WorldLowpass { hz: 0.0 }]);
            }
            let mut buf = vec![0.0f32; 9600];
            render(&mut buf);
            buf[4800..].iter().map(|s| s.abs()).fold(0.0f32, f32::max)
        };
        let open = heard(0.0, false, false);
        assert!(open > 0.1, "the fixture: the tone is heard ({open})");
        let muffled = heard(500.0, false, false);
        assert!(muffled < open * 0.05, "under a 500 Hz medium a world sound kept {muffled} of {open}");
        let helmet = heard(500.0, true, false);
        assert!((helmet - open).abs() < open * 0.01, "a listener-space sound was muffled: {helmet} vs {open}");
        let cleared = heard(500.0, false, true);
        assert!((cleared - open).abs() < open * 0.01, "clearing the medium left it dull: {cleared} vs {open}");
    }

    /// **`audio.duration` comes back once the clip is read, and stays.** A
    /// clip nothing has played is read when asked about (`Decode`), and
    /// its length reaches the script mirror; it stays known after the cache
    /// drops the clip itself. `s:audible()` reads the gain the mixer worked
    /// out at the listener: a sound 51 m off at volume 0.8 on a linear
    /// falloff reads 0.8 times that falloff.
    #[test]
    fn a_clips_duration_and_a_sounds_audible_gain_reach_the_script_mirror() {
        let root = project("duration", &["long.ogg", "hit.ogg"]);
        let world = World::default();
        let (mut a, mut render) = offline(fixed(36_000));
        // No room for an idle clip: one read only for its length is dropped
        // as soon as it is in.
        a.clips = ClipCache::with_decoder(fixed(36_000), 0);
        assert!(a.script_info().durations.get("audio/long.ogg").is_none(), "known before it was read");
        a.apply_script_commands(&world, &root, vec![AudioCmd::Decode { clip: "audio/long.ogg".into() }]);
        let t = Instant::now();
        while a.script_info().durations.get("audio/long.ogg").is_none() && t.elapsed() < Duration::from_secs(5) {
            a.pump(&world, &root);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(a.script_info().durations.get("audio/long.ogg"), Some(&0.75), "36 000 samples at 48 kHz");
        a.pump(&world, &root);
        assert_eq!(a.clips.status("audio/long.ogg"), Some(false), "the fixture: the idle clip was dropped");
        assert_eq!(a.script_info().durations.get("audio/long.ogg"), Some(&0.75), "its length went with it");

        let params = PlayParams {
            volume: 0.8,
            min_distance: 2.0,
            max_distance: 100.0,
            falloff: floptle_audio::Falloff::Linear,
            end: EndBehavior::Loop,
            ..Default::default()
        };
        a.apply_script_commands(
            &world,
            &root,
            vec![AudioCmd::Play { handle: 4, clip: "audio/hit.ogg".into(), at: AudioAt::Pos([0.0, 0.0, -51.0]), params: Box::new(params), start: Box::default() }],
        );
        until_live(&mut a, &world, &root, 4);
        a.advance(&world, &root, Listener::default());
        render(256);
        let want = 0.8 * floptle_audio::spatial::distance_gain(floptle_audio::Falloff::Linear, 51.0, 2.0, 100.0) as f64;
        let got = a.script_info().sounds.get(&4).map(|s| s.audible);
        assert!(got.is_some_and(|g| (g - want).abs() < 1e-5), "audible read {got:?}, not {want}");
        assert_eq!(a.script_info().durations.get("audio/hit.ogg"), Some(&0.75), "a played clip's length is known too");
    }

    /// A playlist polls `isPlaying()` to know when a track has ended. A track
    /// that read as stopped while its file decoded would be skipped at once.
    #[test]
    fn a_sound_waiting_for_its_clip_reads_as_playing_and_keeps_what_it_was_told() {
        let root = project("waiting", &["track.mp3"]);
        let world = World::default();
        let (decode, open, _) = gated(48_000);
        let mut a = system(decode);

        a.apply_script_commands(&world, &root, vec![play(1, "audio/track.mp3")]);
        let st = a.script_info().sounds[&1];
        assert!(st.playing && st.loading, "a sound waiting for its clip read as {st:?}");
        assert_eq!(a.live_voices(), 0, "a waiting sound is not mixing");

        a.apply_script_commands(
            &world,
            &root,
            vec![AudioCmd::Seek { handle: 1, secs: 0.5 }, AudioCmd::Pause { handle: 1, paused: true }],
        );
        let st = a.script_info().sounds[&1];
        assert!(st.paused && (st.position - 0.5).abs() < 1e-6, "lost what it was told: {st:?}");

        open.send(()).unwrap();
        until_live(&mut a, &world, &root, 1);
        let st = a.script_info().sounds[&1];
        assert!(st.playing && !st.loading, "started, and still says loading: {st:?}");
        assert_eq!(a.live_voices(), 1);
    }

    #[test]
    fn a_sound_stopped_before_its_clip_arrives_never_starts() {
        let root = project("stopped", &["track.mp3", "other.mp3"]);
        let world = World::default();
        let (decode, open, _) = gated(48_000);
        let mut a = system(decode);

        a.apply_script_commands(&world, &root, vec![play(1, "audio/track.mp3"), play(2, "audio/other.mp3")]);
        a.apply_script_commands(&world, &root, vec![AudioCmd::Stop { handle: 1, fade: None }]);
        assert!(!a.script_info().sounds.contains_key(&1), "a stopped sound still reads as playing");

        open.send(()).unwrap();
        open.send(()).unwrap();
        until_live(&mut a, &world, &root, 2);
        assert!(!a.sounds.contains_key(&1), "a sound stopped while it waited started anyway");
        assert_eq!(a.live_voices(), 1);
    }

    /// A long track can be bigger than the whole idle budget on its own. It is
    /// idle for the moment between arriving and its voice starting, and must
    /// not be dropped in that moment.
    #[test]
    fn a_clip_bigger_than_the_whole_idle_budget_still_plays() {
        let root = project("huge", &["long.ogg"]);
        let world = World::default();
        let mut a = system(fixed(100_000));
        a.clips = ClipCache::with_decoder(fixed(100_000), 1_000);
        a.apply_script_commands(&world, &root, vec![play(1, "audio/long.ogg")]);
        until_live(&mut a, &world, &root, 1);
    }

    /// A dedicated server runs the game's `audio.play` calls and has no device.
    /// It used to decode every clip it was asked for, music included, and
    /// then throw the result away.
    #[test]
    fn a_host_with_no_output_decodes_nothing() {
        let root = project("silent", &["track.mp3"]);
        let world = World::default();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let inner = fixed(16);
        let decode: crate::audio_clips::Decoder = std::sync::Arc::new(move |p: &Path, m| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            inner(p, m)
        });
        let mut a = AudioSystem {
            engine_failed: true,
            clips: ClipCache::with_decoder(decode, IDLE_BUDGET_BYTES),
            ..Default::default()
        };
        a.apply_script_commands(&world, &root, vec![play(1, "audio/track.mp3")]);
        a.preload(&root, "audio/track.mp3");
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0, "decoded with nothing to play it on");
        assert_eq!(a.clip_status("audio/track.mp3"), Some(true), "a preload must not wait forever on a server");
    }

    // ---- streaming, fades, crossfades ----------------------------------------

    /// A 16-bit mono WAV of `secs` of a constant `level`: what is heard is
    /// exactly the gain on it.
    fn constant_wav(path: &Path, secs: f32, level: f32) {
        let rate = 8_000u32;
        let n = (rate as f32 * secs) as usize;
        let mut b = Vec::with_capacity(44 + n * 2);
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + n as u32 * 2).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        for v in [1u16, 1] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&(rate * 2).to_le_bytes());
        for v in [2u16, 16] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(b"data");
        b.extend_from_slice(&(n as u32 * 2).to_le_bytes());
        let s = (level * 32_767.0) as i16;
        for _ in 0..n {
            b.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, b).unwrap();
    }

    /// An `AudioSystem` mixed by hand with the real decoder, and a renderer
    /// that hands back the left channel.
    fn offline_real() -> (AudioSystem, impl FnMut(usize) -> Vec<f32>) {
        let (engine, mut render) = AudioEngine::offline(48_000);
        let a = AudioSystem { engine: Some(engine), ..Default::default() };
        (a, move |frames: usize| {
            let mut buf = vec![0.0f32; frames * 2];
            render(&mut buf);
            buf.iter().step_by(2).copied().collect()
        })
    }

    fn play_start(handle: u32, clip: &str, looped: bool, start: PlayStart) -> AudioCmd {
        let params = PlayParams { end: if looped { EndBehavior::Loop } else { EndBehavior::Stop }, ..Default::default() };
        AudioCmd::Play { handle, clip: clip.into(), at: AudioAt::Flat, params: Box::new(params), start: Box::new(start) }
    }

    /// Render until `handle`'s voice has passed its stream's prime, so what
    /// is measured next is the sound and not its start.
    fn until_heard(a: &mut AudioSystem, render: &mut impl FnMut(usize) -> Vec<f32>, world: &World, root: &Path, handle: u32) {
        until_live(a, world, root, handle);
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            if render(256).iter().any(|s| s.abs() > 1e-3) {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("the sound never became audible");
    }

    /// **A long clip streams through the editor; a short one is decoded as
    /// before.** The 70-second file is past the threshold, so the cache keeps
    /// only its header, holds no decoded audio for it, and the sound plays.
    /// A resume — play, then seek, on the same frame — starts the stream at
    /// the place asked for.
    #[test]
    fn a_long_clip_streams_and_resumes_where_it_was_asked_to() {
        let root = project("stream-long", &[]);
        constant_wav(&root.join("audio/area.wav"), 70.0, 0.5);
        constant_wav(&root.join("audio/hit.wav"), 0.5, 0.5);
        let world = World::default();
        let (mut a, mut render) = offline_real();
        a.apply_script_commands(
            &world,
            &root,
            vec![play(1, "audio/area.wav"), AudioCmd::Seek { handle: 1, secs: 42.0 }, play(2, "audio/hit.wav")],
        );
        until_heard(&mut a, &mut render, &world, &root, 1);
        until_live(&mut a, &world, &root, 2);
        assert_eq!(a.clips.resident_bytes(), 4 * 4_000, "only the short clip is held decoded");
        assert!(matches!(a.clips.peek("audio/area.wav", LoadMode::Auto), ClipState::Ready(Playable::Stream(_))));
        assert!(matches!(a.clips.peek("audio/hit.wav", LoadMode::Auto), ClipState::Ready(Playable::Clip(_))));
        render(4_800);
        let info = a.script_info();
        let at = info.sounds[&1].position;
        assert!((42.0..42.5).contains(&at), "resumed at {at} s, not 42");
        assert_eq!(info.durations.get("audio/area.wav"), Some(&70.0), "audio.duration knows a streamed clip's length");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// **A fade out runs on the mix's clock, not the game's.** With no game
    /// frame at all after `stop{ fade = 0.5 }` — a game paused, or hitched —
    /// the sound falls on its curve and is gone half a second later.
    #[test]
    fn a_fade_out_runs_with_no_game_frames() {
        let root = project("fade-paused", &[]);
        constant_wav(&root.join("audio/music.wav"), 5.0, 0.5);
        let world = World::default();
        let (mut a, mut render) = offline_real();
        a.apply_script_commands(&world, &root, vec![play_start(1, "audio/music.wav", true, PlayStart::default())]);
        until_heard(&mut a, &mut render, &world, &root, 1);
        let full = render(2_400)[2_000];
        let fade = StopFade { secs: 0.5, curve: floptle_audio::FadeCurve::EqualPower };
        a.apply_script_commands(&world, &root, vec![AudioCmd::Stop { handle: 1, fade: Some(fade) }]);
        // From here on nothing ticks the game: only the mix runs.
        let out = render(12_000);
        let want = full * (12_000.0f32 / 24_000.0 * std::f32::consts::FRAC_PI_2).cos();
        assert!((out[11_999] - want).abs() < full * 0.02, "a quarter second in: {} vs {want}", out[11_999]);
        let out = render(12_288 + 1_024);
        assert!(out[11_990] > 0.0, "the fade ended early");
        assert!(out[12_000..].iter().all(|s| s.abs() < 1e-6), "still heard after its fade: {:?}", &out[11_995..12_005]);
        let eng = a.engine.as_ref().unwrap();
        assert!(eng.drain_finished().len() == 1, "the voice did not end with its fade");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// **A crossfade hands over without a dip or a gap, and frees the old
    /// sound.** The new clip is still being read when the crossfade is asked
    /// for, and the old one plays on at full until it can start. Linear on
    /// two equal signals sums to exactly the level of one, through the whole
    /// fade; afterwards the old sound has ended and only the new one is
    /// left.
    #[test]
    fn a_crossfade_holds_the_level_and_frees_the_old_sound() {
        let root = project("crossfade", &[]);
        constant_wav(&root.join("audio/a.wav"), 3.0, 0.5);
        constant_wav(&root.join("audio/b.wav"), 3.0, 0.5);
        let world = World::default();
        let (mut a, mut render) = offline_real();
        a.apply_script_commands(&world, &root, vec![play_start(1, "audio/a.wav", true, PlayStart::default())]);
        until_heard(&mut a, &mut render, &world, &root, 1);
        let full = render(2_400)[2_000];
        let start = PlayStart { fade_in: Some(0.5), fade_curve: floptle_audio::FadeCurve::Linear, replaces: Some(1), ..Default::default() };
        a.apply_script_commands(&world, &root, vec![play_start(2, "audio/b.wav", true, start)]);
        assert!(a.sounds[&2].voice.is_err(), "the fixture: b is still being read");
        let waiting = render(4_800);
        assert!(waiting.iter().all(|s| (s - full).abs() < 1e-4), "the old sound dipped before the new one could start");
        until_live(&mut a, &world, &root, 2);
        let out = render(36_000);
        let worst = out.iter().map(|s| (s - full).abs()).fold(0.0f32, f32::max);
        assert!(worst < full * 0.01, "the crossfade moved the level by {worst} (of {full})");
        a.advance(&world, &root, Listener::default());
        assert!(!a.sounds.contains_key(&1), "the old sound is still held after its fade out");
        assert_eq!(a.live_voices(), 1);
        assert_eq!(a.engine.as_ref().unwrap().active_voices(), 1, "the mixer still has the old voice");
        let _ = std::fs::remove_dir_all(&root);
    }
}
