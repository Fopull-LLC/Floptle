//! The Lua `audio` API: fire-and-forget one-shots (`audio.play`), sound
//! handles, mixer-track control, and the `node:sound()` handle for a node's
//! `AudioSource` component.
//!
//! Same decoupling as anim/vfx: every call queues an [`AudioCmd`] the editor
//! drains after `run` and applies to the real audio engine; state reads come
//! from the [`AudioInfo`] mirror the editor feeds before `run`.

use std::cell::RefCell;
use std::rc::Rc;

use floptle_audio::{EndBehavior, FadeCurve, Falloff, PlayParams, SpatialMode};
use mlua::{Lua, Table, Value};

use crate::{AudioAt, AudioCmd, AudioInfo, PlayStart, StopFade};

/// The shared bridges the `audio` closures capture.
pub(crate) struct AudioBridges {
    pub commands: Rc<RefCell<Vec<AudioCmd>>>,
    pub info: Rc<RefCell<AudioInfo>>,
    /// Next script-side sound handle id (monotonic within a play session).
    pub next_handle: Rc<RefCell<u32>>,
}

/// Every key an `audio.play` options table reads. Anything else is refused.
pub(crate) const PLAY_KEYS: &[&str] = &[
    "volume", "pitch", "pan", "minDistance", "maxDistance", "mode", "falloff", "track",
    "endBehavior", "loop", "sends", "lowpass", "group", "priority", "airAbsorption",
    "lowpassFalloff", "listenerSpace", "stream", "fadeIn", "fadeCurve",
];

/// `audio.crossfade` reads `audio.play`'s options, except `fadeIn`: its
/// seconds are the fade in.
pub(crate) const CROSSFADE_KEYS: &[&str] = &[
    "volume", "pitch", "pan", "track", "endBehavior", "loop", "sends", "lowpass", "group",
    "priority", "stream", "fadeCurve",
];

/// What `sound:stop{...}` reads.
pub(crate) const STOP_KEYS: &[&str] = &["fade", "curve"];

/// The longest fade the engine takes, in seconds: an hour. Past it a number
/// is a unit mistake (milliseconds), and saying so beats a fade nobody hears.
const MAX_FADE_SECS: f64 = 3600.0;

fn fade_curve(t: &Table, call: &str, key: &str) -> mlua::Result<FadeCurve> {
    match crate::opts::opt_str(t, call, key)? {
        Some(s) => crate::opts::parse_enum(call, key, &s, FadeCurve::ACCEPTS, FadeCurve::parse),
        None => Ok(FadeCurve::default()),
    }
}

/// The options of a play that are about how it starts: `stream`, `fadeIn`,
/// `fadeCurve`. The keys were checked by [`parse_params`].
fn parse_start(opts: Option<&Table>, call: &str) -> mlua::Result<PlayStart> {
    let mut start = PlayStart::default();
    let Some(t) = opts else { return Ok(start) };
    start.stream = crate::opts::opt_bool(t, call, "stream")?;
    start.fade_in = crate::opts::opt_num(t, call, "fadeIn", 0.0, MAX_FADE_SECS)?.map(|v| v as f32);
    start.fade_curve = fade_curve(t, call, "fadeCurve")?;
    Ok(start)
}

/// Read a play-options table into `PlayParams`, refusing anything it does not
/// understand.
///
/// Enum strings are case-insensitive (`mode = "spatial"`, `falloff = "linear"`,
/// `endBehavior = "destroy"`, `loop = true`). A near-miss such as
/// `mode = "spacial"` raises rather than leaving the default in place, since a
/// positional sound played flat at full volume everywhere is a mix that merely
/// sounds wrong.
fn parse_params(opts: Option<&Table>) -> mlua::Result<PlayParams> {
    parse_params_for(opts, "audio.play", PLAY_KEYS)
}

fn parse_params_for(opts: Option<&Table>, call: &str, keys: &[&str]) -> mlua::Result<PlayParams> {
    use crate::opts::{check_keys, parse_enum};
    let mut p = PlayParams::default();
    let Some(t) = opts else { return Ok(p) };
    check_keys(t, keys, call)?;
    let num = |key: &str| t.raw_get::<f64>(key).ok();
    if let Some(v) = num("volume") {
        p.volume = v as f32;
    }
    if let Some(v) = num("pitch") {
        p.pitch = v as f32;
    }
    if let Some(v) = num("pan") {
        p.pan = v as f32;
    }
    if let Some(v) = num("minDistance") {
        p.min_distance = v as f32;
    }
    if let Some(v) = num("maxDistance") {
        p.max_distance = v as f32;
    }
    // Each of these calls the same parser the engine acts on, and offers that
    // parser's own `ACCEPTS` list — so the message cannot describe a behaviour the
    // code does not have.
    if let Ok(s) = t.raw_get::<String>("mode") {
        p.mode = parse_enum(call, "mode", &s, SpatialMode::ACCEPTS, SpatialMode::parse)?;
    }
    if let Ok(s) = t.raw_get::<String>("falloff") {
        p.falloff = parse_enum(call, "falloff", &s, Falloff::ACCEPTS, Falloff::parse)?;
    }
    if let Ok(s) = t.raw_get::<String>("track") {
        p.track = s;
    }
    if let Ok(s) = t.raw_get::<String>("endBehavior") {
        p.end =
            parse_enum(call, "endBehavior", &s, EndBehavior::ACCEPTS, EndBehavior::parse)?;
    }
    // `loop = true` is the friendlier spelling of endBehavior = "Loop".
    if let Ok(true) = t.raw_get::<bool>("loop") {
        p.end = EndBehavior::Loop;
    }
    match t.raw_get::<Value>("sends")? {
        Value::Nil => {}
        v => {
            for (track, level) in crate::voice_api::read_sends(v, call)? {
                p.set_send(&track, level);
            }
        }
    }
    if let Some(v) = num("lowpass") {
        p.lowpass = v.max(0.0) as f32;
    }
    match t.raw_get::<Value>("group")? {
        Value::Nil => {}
        Value::String(s) => p.group = s.to_str()?.to_string(),
        v => {
            return Err(mlua::Error::runtime(format!(
                "{call}: `group` takes a group name (a string), got {}",
                v.type_name()
            )));
        }
    }
    if let Some(v) = num("priority") {
        p.priority = v.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32;
    }
    if let Some(v) = crate::opts::opt_num(t, call, "airAbsorption", 0.0, 1.0e6)? {
        p.air_absorption = v as f32;
    }
    match t.raw_get::<Value>("listenerSpace")? {
        Value::Nil => {}
        Value::Boolean(b) => p.listener_space = b,
        v => {
            return Err(mlua::Error::runtime(format!(
                "{call}: `listenerSpace` is true or false, got {}",
                v.type_name()
            )));
        }
    }
    match t.raw_get::<Value>("lowpassFalloff")? {
        Value::Nil => {}
        Value::Table(c) => {
            check_keys(&c, &["near", "far"], "audio.play lowpassFalloff")?;
            let hz = |k: &str| -> mlua::Result<f32> {
                match crate::opts::opt_num(&c, call, k, 1.0, 1.0e6)? {
                    Some(v) => Ok(v as f32),
                    None => Err(mlua::Error::runtime(format!(
                        "{call}: `lowpassFalloff` is {{near = Hz, far = Hz}}, and `{k}` is missing"
                    ))),
                }
            };
            p.lowpass_falloff = Some(floptle_audio::LowpassFalloff { near: hz("near")?, far: hz("far")? });
        }
        v => {
            return Err(mlua::Error::runtime(format!(
                "{call}: `lowpassFalloff` is {{near = Hz, far = Hz}}, got {}",
                v.type_name()
            )));
        }
    }
    Ok(p)
}

/// One mixer track as `audio.tracks()` and `track:info()` give it.
fn track_table(lua: &Lua, t: &crate::TrackInfo) -> mlua::Result<Table> {
    let o = lua.create_table()?;
    o.raw_set("name", t.name.as_str())?;
    o.raw_set("gainDb", t.gain_db)?;
    o.raw_set("pan", t.pan)?;
    o.raw_set("muted", t.muted)?;
    o.raw_set("soloed", t.soloed)?;
    if let Some(out) = &t.output {
        o.raw_set("output", out.as_str())?;
    }
    o.raw_set("lowpass", t.lowpass)?;
    o.raw_set("effects", t.effects)?;
    Ok(o)
}

fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => Some(*n),
        Value::Integer(i) => Some(*i as f64),
        _ => None,
    }
}

/// The table a script holds for a sound it started.
fn sound_handle(lua: &Lua, handle: u32) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.raw_set("__sound", handle)?;
    if let Ok(mt) = lua.named_registry_value::<Table>("floptle_sound_mt") {
        t.set_metatable(Some(mt));
    }
    Ok(t)
}

pub(crate) fn install_audio_api(lua: &Lua, b: &AudioBridges) -> mlua::Result<()> {
    // ---- the sound handle (returned by audio.play) --------------------------
    let methods = lua.create_table()?;
    for (name, paused) in [("pause", true), ("resume", false)] {
        let cmds = b.commands.clone();
        methods.set(
            name,
            lua.create_function(move |_, this: Table| {
                let id: u32 = this.raw_get("__sound")?;
                cmds.borrow_mut().push(AudioCmd::Pause { handle: id, paused });
                Ok(())
            })?,
        )?;
    }
    {
        // s:stop([{ fade = seconds, curve = "equalPower" | "linear" }]) —
        // with a fade, it fades out over that long on the mix's own clock
        // (so it carries on under a paused game) and then stops.
        let cmds = b.commands.clone();
        methods.set(
            "stop",
            lua.create_function(move |_, (this, opts): (Table, Value)| {
                const CALL: &str = "sound:stop";
                let id: u32 = this.raw_get("__sound")?;
                let fade = match opts {
                    Value::Nil => None,
                    Value::Table(t) => {
                        crate::opts::check_keys(&t, STOP_KEYS, CALL)?;
                        let secs = crate::opts::opt_num(&t, CALL, "fade", 0.0, MAX_FADE_SECS)?;
                        let curve = fade_curve(&t, CALL, "curve")?;
                        secs.map(|s| StopFade { secs: s as f32, curve })
                    }
                    v => {
                        return Err(mlua::Error::runtime(format!(
                            "{CALL}: takes nothing, or options by name as in sound:stop{{ fade = 2 }}; got {}",
                            v.type_name()
                        )));
                    }
                };
                cmds.borrow_mut().push(AudioCmd::Stop { handle: id, fade });
                Ok(())
            })?,
        )?;
    }
    for field in ["volume", "pitch", "pan", "lowpass"] {
        let cmds = b.commands.clone();
        // setVolume / setPitch / setPan
        let name = format!("set{}{}", field[..1].to_uppercase(), &field[1..]);
        methods.set(
            name.as_str(),
            lua.create_function(move |_, (this, v): (Table, f64)| {
                let id: u32 = this.raw_get("__sound")?;
                cmds.borrow_mut().push(AudioCmd::SetParam {
                    handle: id,
                    field: field.to_string(),
                    value: v,
                });
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = b.commands.clone();
        methods.set(
            "setSend",
            lua.create_function(move |_, (this, track, level): (Table, String, f64)| {
                let id: u32 = this.raw_get("__sound")?;
                cmds.borrow_mut().push(AudioCmd::SetSend { handle: id, track, level: level.clamp(0.0, 4.0) as f32 });
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = b.commands.clone();
        methods.set(
            "setTrack",
            lua.create_function(move |_, (this, track): (Table, String)| {
                let id: u32 = this.raw_get("__sound")?;
                cmds.borrow_mut().push(AudioCmd::SetTrack { handle: id, track });
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = b.commands.clone();
        methods.set(
            "setPosition",
            lua.create_function(move |_, (this, x, y, z): (Table, f64, f64, f64)| {
                let id: u32 = this.raw_get("__sound")?;
                cmds.borrow_mut().push(AudioCmd::Move { handle: id, pos: [x, y, z] });
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = b.commands.clone();
        methods.set(
            "seek",
            lua.create_function(move |_, (this, secs): (Table, f64)| {
                let id: u32 = this.raw_get("__sound")?;
                cmds.borrow_mut().push(AudioCmd::Seek { handle: id, secs });
                Ok(())
            })?,
        )?;
    }
    {
        let inf = b.info.clone();
        methods.set(
            "isPlaying",
            lua.create_function(move |_, this: Table| {
                let id: u32 = this.raw_get("__sound")?;
                Ok(inf.borrow().sounds.get(&id).map(|s| s.playing).unwrap_or(false))
            })?,
        )?;
    }
    {
        let inf = b.info.clone();
        methods.set(
            "position",
            lua.create_function(move |_, this: Table| {
                let id: u32 = this.raw_get("__sound")?;
                Ok(inf.borrow().sounds.get(&id).map(|s| s.position).unwrap_or(0.0))
            })?,
        )?;
    }
    {
        // s:audible() → the gain the listener gets from it, 0..1 at volume 1.
        let inf = b.info.clone();
        methods.set(
            "audible",
            lua.create_function(move |_, this: Table| {
                let id: u32 = this.raw_get("__sound")?;
                Ok(inf.borrow().sounds.get(&id).map_or(0.0, |s| s.audible))
            })?,
        )?;
    }
    {
        let inf = b.info.clone();
        methods.set(
            "isLoading",
            lua.create_function(move |_, this: Table| {
                let id: u32 = this.raw_get("__sound")?;
                Ok(inf.borrow().sounds.get(&id).is_some_and(|s| s.loading))
            })?,
        )?;
    }
    let sound_mt = lua.create_table()?;
    sound_mt.set("__index", methods)?;
    lua.set_named_registry_value("floptle_sound_mt", sound_mt)?;

    // ---- the mixer track handle (audio.track("Music")) ----------------------
    let tmethods = lua.create_table()?;
    {
        let cmds = b.commands.clone();
        tmethods.set(
            "setVolume",
            lua.create_function(move |_, (this, db): (Table, f64)| {
                let track: String = this.raw_get("__track")?;
                cmds.borrow_mut().push(AudioCmd::TrackVolume { track, db });
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = b.commands.clone();
        tmethods.set(
            "setPan",
            lua.create_function(move |_, (this, pan): (Table, f64)| {
                let track: String = this.raw_get("__track")?;
                cmds.borrow_mut().push(AudioCmd::TrackPan { track, pan });
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = b.commands.clone();
        tmethods.set(
            "setMuted",
            lua.create_function(move |_, (this, muted): (Table, bool)| {
                let track: String = this.raw_get("__track")?;
                cmds.borrow_mut().push(AudioCmd::TrackMuted { track, muted });
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = b.commands.clone();
        tmethods.set(
            "setSoloed",
            lua.create_function(move |_, (this, soloed): (Table, bool)| {
                let track: String = this.raw_get("__track")?;
                cmds.borrow_mut().push(AudioCmd::TrackSoloed { track, soloed });
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = b.commands.clone();
        tmethods.set(
            "setLowpass",
            lua.create_function(move |_, (this, hz): (Table, f64)| {
                let track: String = this.raw_get("__track")?;
                cmds.borrow_mut().push(AudioCmd::TrackLowpass { track, hz: hz.max(0.0) });
                Ok(())
            })?,
        )?;
    }
    {
        // Slots count from 1, the way the Mixer tab lists the chain.
        let cmds = b.commands.clone();
        tmethods.set(
            "setBypass",
            lua.create_function(move |_, (this, slot, on): (Table, i64, bool)| {
                let track: String = this.raw_get("__track")?;
                if slot < 1 {
                    return Err(mlua::Error::runtime(format!(
                        "track:setBypass: effect slots count from 1, got {slot}"
                    )));
                }
                cmds.borrow_mut().push(AudioCmd::TrackBypass { track, slot: slot as usize - 1, on });
                Ok(())
            })?,
        )?;
    }
    {
        // track:info() — the same table audio.tracks() lists, or nil when the
        // track has gone.
        let inf = b.info.clone();
        tmethods.set(
            "info",
            lua.create_function(move |lua, this: Table| {
                let track: String = this.raw_get("__track")?;
                let inf = inf.borrow();
                match inf.tracks.iter().find(|t| t.name == track) {
                    Some(t) => Ok(Value::Table(track_table(lua, t)?)),
                    None => Ok(Value::Nil),
                }
            })?,
        )?;
    }
    let track_mt = lua.create_table()?;
    track_mt.set("__index", tmethods)?;
    lua.set_named_registry_value("floptle_audio_track_mt", track_mt)?;

    // ---- the `audio` global --------------------------------------------------
    let audio = lua.create_table()?;
    {
        // audio.play(clip [, node | x, y, z] [, opts]) → sound handle.
        //   audio.play("audio/ding.ogg")                      -- flat (UI/music)
        //   audio.play("audio/hit.ogg", 4, 1, -2, {…})        -- at a world point
        //   audio.play("audio/engine.ogg", carNode, {loop = true}) -- follows the node
        let cmds = b.commands.clone();
        let next = b.next_handle.clone();
        audio.set(
            "play",
            lua.create_function(
                move |lua,
                      (clip, a, c1, c2, c3): (
                    String,
                    Option<Value>,
                    Option<Value>,
                    Option<Value>,
                    Option<Value>,
                )| {
                    let (at, opts) = match &a {
                        None => (AudioAt::Flat, None),
                        Some(Value::Table(t)) => {
                            if let Ok(id) = t.raw_get::<u32>("__id") {
                                let o = match &c1 {
                                    Some(Value::Table(o)) => Some(o.clone()),
                                    _ => None,
                                };
                                (AudioAt::Node(id), o)
                            } else {
                                (AudioAt::Flat, Some(t.clone()))
                            }
                        }
                        Some(v) if as_f64(v).is_some() => {
                            let x = as_f64(v).unwrap_or(0.0);
                            let y = c1.as_ref().and_then(as_f64).unwrap_or(0.0);
                            let z = c2.as_ref().and_then(as_f64).unwrap_or(0.0);
                            let o = match &c3 {
                                Some(Value::Table(o)) => Some(o.clone()),
                                _ => None,
                            };
                            (AudioAt::Pos([x, y, z]), o)
                        }
                        _ => (AudioAt::Flat, None),
                    };
                    let params = parse_params(opts.as_ref())?;
                    let start = parse_start(opts.as_ref(), "audio.play")?;
                    let handle = {
                        let mut n = next.borrow_mut();
                        *n += 1;
                        *n
                    };
                    cmds.borrow_mut().push(AudioCmd::Play {
                        handle,
                        clip,
                        at,
                        params: Box::new(params),
                        start: Box::new(start),
                    });
                    sound_handle(lua, handle)
                },
            )?,
        )?;
    }
    {
        // audio.crossfade(from, clip, seconds [, opts]) → the new sound.
        // `from` (a sound, or nil) fades out over `seconds` as `clip` fades
        // in, both starting the moment the new one can play, so a clip
        // still loading never leaves a gap. Flat, like music.
        let cmds = b.commands.clone();
        let next = b.next_handle.clone();
        audio.set(
            "crossfade",
            lua.create_function(move |lua, (from, clip, secs, opts): (Value, String, f64, Option<Table>)| {
                const CALL: &str = "audio.crossfade";
                let from = match from {
                    Value::Nil => None,
                    Value::Table(t) => match t.raw_get::<Option<u32>>("__sound")? {
                        Some(h) => Some(h),
                        None => {
                            return Err(mlua::Error::runtime(format!(
                                "{CALL}(from, clip, seconds [, opts]): `from` is a sound audio.play returned, or nil"
                            )));
                        }
                    },
                    v => {
                        return Err(mlua::Error::runtime(format!(
                            "{CALL}(from, clip, seconds [, opts]): `from` is a sound audio.play returned, or nil; got {}",
                            v.type_name()
                        )));
                    }
                };
                let secs = crate::opts::require_range(CALL, "seconds", secs, 0.0, MAX_FADE_SECS)?;
                if let Some(t) = &opts
                    && t.raw_get::<Value>("fadeIn")? != Value::Nil
                {
                    return Err(mlua::Error::runtime(format!(
                        "{CALL}: no option called `fadeIn` here; the crossfade's seconds are its fade in"
                    )));
                }
                let mut params = parse_params_for(opts.as_ref(), CALL, CROSSFADE_KEYS)?;
                params.mode = SpatialMode::Flat;
                let mut start = parse_start(opts.as_ref(), CALL)?;
                start.fade_in = Some(secs as f32);
                start.replaces = from;
                let handle = {
                    let mut n = next.borrow_mut();
                    *n += 1;
                    *n
                };
                cmds.borrow_mut().push(AudioCmd::Play {
                    handle,
                    clip,
                    at: AudioAt::Flat,
                    params: Box::new(params),
                    start: Box::new(start),
                });
                sound_handle(lua, handle)
            })?,
        )?;
    }
    {
        let cmds = b.commands.clone();
        audio.set(
            "stopAll",
            lua.create_function(move |_, ()| {
                cmds.borrow_mut().push(AudioCmd::StopAll);
                Ok(())
            })?,
        )?;
    }
    {
        // audio.track("Music") → mixer-track handle ("Master" = the master),
        // or nil when the project's mixer has no such track. A handle to a
        // track that is not there took every setVolume without a word, and
        // a sound sent to it played through Master.
        let inf = b.info.clone();
        audio.set(
            "track",
            lua.create_function(move |lua, name: String| {
                {
                    let inf = inf.borrow();
                    if inf.mixer && !inf.tracks.iter().any(|t| t.name == name) {
                        return Ok(Value::Nil);
                    }
                }
                let t = lua.create_table()?;
                t.raw_set("__track", name)?;
                if let Ok(mt) = lua.named_registry_value::<Table>("floptle_audio_track_mt") {
                    t.set_metatable(Some(mt));
                }
                Ok(Value::Table(t))
            })?,
        )?;
    }
    {
        // audio.tracks() → { {name=, gainDb=, pan=, muted=, soloed=, output=,
        // lowpass=, effects=}, ... }, Master first: the mixer as this play
        // session has it, script changes included.
        let inf = b.info.clone();
        audio.set(
            "tracks",
            lua.create_function(move |lua, ()| {
                let inf = inf.borrow();
                let out = lua.create_table()?;
                for (i, t) in inf.tracks.iter().enumerate() {
                    out.raw_set(i + 1, track_table(lua, t)?)?;
                }
                Ok(out)
            })?,
        )?;
    }
    {
        // audio.limit(group, maxVoices) — cap how many voices a group plays
        // at once; nil lifts the cap.
        let cmds = b.commands.clone();
        audio.set(
            "limit",
            lua.create_function(move |_, (group, max): (String, Option<f64>)| {
                if group.is_empty() {
                    return Err(mlua::Error::runtime("audio.limit(group, maxVoices): the group name is empty"));
                }
                let max = match max {
                    None => None,
                    Some(n) if n.is_finite() && n >= 0.0 => Some(n.round().min(u32::MAX as f64) as u32),
                    Some(n) => {
                        return Err(mlua::Error::runtime(format!(
                            "audio.limit(group, maxVoices): maxVoices is 0 or more, or nil for no limit; got {n}"
                        )));
                    }
                };
                cmds.borrow_mut().push(AudioCmd::GroupLimit { group, max });
                Ok(())
            })?,
        )?;
    }
    {
        // audio.setWorldLowpass(hz) — the listener's medium: muffle every
        // sound out in the world; nil or 0 clears it.
        let cmds = b.commands.clone();
        audio.set(
            "setWorldLowpass",
            lua.create_function(move |_, hz: Option<f64>| {
                let hz = hz.unwrap_or(0.0);
                if !(hz.is_finite() && hz >= 0.0) {
                    return Err(mlua::Error::runtime(format!(
                        "audio.setWorldLowpass(hz): hz is 0 or more (0 or nil = clear air), got {hz}"
                    )));
                }
                cmds.borrow_mut().push(AudioCmd::WorldLowpass { hz: hz.min(1.0e6) as f32 });
                Ok(())
            })?,
        )?;
    }
    {
        // audio.duration(clip) → its length in seconds, or nil until it has
        // been read; asking starts the read.
        let inf = b.info.clone();
        let cmds = b.commands.clone();
        audio.set(
            "duration",
            lua.create_function(move |_, clip: String| {
                if let Some(secs) = inf.borrow().durations.get(&clip) {
                    return Ok(Some(*secs));
                }
                cmds.borrow_mut().push(AudioCmd::Decode { clip });
                Ok(None)
            })?,
        )?;
    }
    {
        // audio.groupCount(group) → how many voices the group is playing.
        let inf = b.info.clone();
        audio.set(
            "groupCount",
            lua.create_function(move |_, group: String| {
                Ok(inf.borrow().groups.iter().find(|(g, _)| *g == group).map_or(0, |(_, n)| *n))
            })?,
        )?;
    }
    lua.globals().set("audio", audio)?;

    // ---- node:sound() — handle for the node's AudioSource component ---------
    let smethods = lua.create_table()?;
    for (name, which) in [("play", 0u8), ("stop", 1), ("pause", 2), ("resume", 3)] {
        let cmds = b.commands.clone();
        smethods.set(
            name,
            lua.create_function(move |_, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                cmds.borrow_mut().push(match which {
                    0 => AudioCmd::SourcePlay { ent: e },
                    1 => AudioCmd::SourceStop { ent: e },
                    2 => AudioCmd::SourcePause { ent: e, paused: true },
                    _ => AudioCmd::SourcePause { ent: e, paused: false },
                });
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = b.commands.clone();
        smethods.set(
            "setClip",
            lua.create_function(move |_, (this, clip): (Table, String)| {
                let e: u32 = this.raw_get("__id")?;
                cmds.borrow_mut().push(AudioCmd::SourceSetClip { ent: e, clip });
                Ok(())
            })?,
        )?;
    }
    {
        let cmds = b.commands.clone();
        smethods.set(
            "seek",
            lua.create_function(move |_, (this, secs): (Table, f64)| {
                let e: u32 = this.raw_get("__id")?;
                cmds.borrow_mut().push(AudioCmd::SourceSeek { ent: e, secs });
                Ok(())
            })?,
        )?;
    }
    {
        let inf = b.info.clone();
        smethods.set(
            "isPlaying",
            lua.create_function(move |_, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                Ok(inf.borrow().sources.get(&e).map(|s| s.playing).unwrap_or(false))
            })?,
        )?;
    }
    {
        let inf = b.info.clone();
        smethods.set(
            "position",
            lua.create_function(move |_, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                Ok(inf.borrow().sources.get(&e).map(|s| s.position).unwrap_or(0.0))
            })?,
        )?;
    }
    {
        let inf = b.info.clone();
        smethods.set(
            "audible",
            lua.create_function(move |_, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                Ok(inf.borrow().sources.get(&e).map_or(0.0, |s| s.audible))
            })?,
        )?;
    }
    {
        let inf = b.info.clone();
        smethods.set(
            "isLoading",
            lua.create_function(move |_, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                Ok(inf.borrow().sources.get(&e).is_some_and(|s| s.loading))
            })?,
        )?;
    }
    let src_mt = lua.create_table()?;
    src_mt.set("__index", smethods)?;
    lua.set_named_registry_value("floptle_sound_src_mt", src_mt)?;

    // Attach `sound()` to the node methods table (installed by the handle
    // API — must run after `install_handle_api`).
    if let Ok(node_methods) = lua.named_registry_value::<Table>("floptle_node_methods") {
        node_methods.set(
            "sound",
            lua.create_function(move |lua, this: Table| {
                let e: u32 = this.raw_get("__id")?;
                let t = lua.create_table()?;
                t.raw_set("__id", e)?;
                if let Ok(mt) = lua.named_registry_value::<Table>("floptle_sound_src_mt") {
                    t.set_metatable(Some(mt));
                }
                Ok(t)
            })?,
        )?;
    }
    Ok(())
}
