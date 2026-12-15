# Animation, particles & sound

The three things that make a scene feel alive, driven from a script.

Part of the [scripting guide](../scripting.md) · [every call, as a reference](../lua-api.md)

## Contents

- [9. Animation: `node:animator()`](#9-animation-nodeanimator)
- [10. Particles: `node:particles()`](#10-particles-nodeparticles)
- [11. Audio: `audio.play`, `node:sound()` & the mixer](#11-audio-audioplay-nodesound-the-mixer)

---

## 9. Animation: `node:animator()`

Any node with an **Animation Controller** component (or a rigged model with
embedded clips) exposes an animation handle. See `docs/animation.md` for the
full system (controllers, layers, events, the stepped retro look).

```lua
local anim
function start(node)
  anim = node:animator()
end

function update(node, dt)
  local speed = math.sqrt(node.vx^2 + node.vz^2)
  if not node.grounded then anim:play("Jump")
  elseif speed > 6     then anim:play("Run")
  elseif speed > 0.5   then anim:play("Walk")
  else                      anim:play("Idle") end

  if input.pressed("j") then anim:restart("Slash") end -- one-shot attack layer
end

-- called by a ⚑ event key placed on a clip's timeline:
function onSlashHit(node) log("hit frame!") end
```

| Call | What it does |
|---|---|
| `anim:play(state [, fade [, layer]])` | transition (controller decides the fade; safe every frame) |
| `anim:restart(state [, fade [, layer]])` | force re-entry (re-trigger a one-shot) |
| `anim:crossfade(state, fade [, layer])` | transition with an explicit fade |
| `anim:stop([layer [, fade]])` | stop a layer (all if omitted) |
| `anim:setSpeed(x [, layer])` | speed multiplier: the whole animator's, or one layer's |
| `anim:setParam(name, x)` | the number a blend state mixes its clips by |
| `anim:setLayerWeight(layer, w)` | blend a layer over the ones below (0..1) |
| `anim:seek(t [, layer])` | jump the playhead |
| `anim:state([layer])` / `anim:time([layer])` | what's showing / seconds in (`anim:current` is an alias of `anim:state`) |
| `anim:finished([layer])` | a one-shot reached its end |
| `anim:isPlaying([state])` | is a state (or anything) playing |
| `anim:clips()` / `anim:layers()` | available state / layer names |
| `anim:duration(clip)` / `anim:events(clip)` | the clip **as authored** — length in seconds, and its event list |
| `anim:setBoneRot` / `addBoneRot` / `setBonePos` / `addBonePos` | change one bone after the clips, for this frame |
| `anim:reach(tip, target, {pole=})` / `anim:lookAt(bones, target)` | two-bone IK and look-at, for this frame |
| `anim:boneWorld(bone)` | where a bone is: position, yaw, pitch, roll (not the spring bones' drawn swing) |
| `anim:boneDrawn(bone)` | where the last frame drew a bone, spring swing included, same four values |

Bone writes and IK, with a foot-planting recipe, are in
[`docs/animation.md`](../animation.md#bones-from-a-script).

**`anim:duration` / `anim:events` read the asset, not playback**, so they answer
in `start()`, before anything has played a frame. `events` returns
`{ {t = seconds, func = "onHitboxStart"}, ... }` ascending by `t` — an unknown
clip is `nil`, a clip with no events is an empty list.

They exist so an animator can author timing **by eye** while the game still runs
on integer frames. Drop an event on the frame where the strike connects, then
bake it once at load:

```lua
local dur = anim:duration(clipName)
for _, e in ipairs(anim:events(clipName) or {}) do
  if e.func == "onHitboxStart" then
    move.startup = math.floor(e.t / dur * move.frames + 0.5)
  end
end
```

Don't let events *drive* frame-exact gameplay directly: they fire off float
playback time, stepped playback (`sample_fps`) quantises them to its grid, clip
time and gameplay frame disagree mid-crossfade, and a prediction replay
deliberately doesn't re-fire them. Every machine loads the same `.anim.ron`, so
a baked number is identical everywhere and constant thereafter.


**Conditional expressions.** Lua's `and`/`or` chain is an inline if/else —
handy for mapping states to values without an if-ladder:

```lua
local speed = anim:isPlaying("Running") and 2
           or anim:isPlaying("Walking") and 1
           or 0
```

The one gotcha: put the **condition first**. `a and b` yields `b` only when
`a` is truthy, so `2 and anim:isPlaying("Running")` gives you the *boolean*,
not the 2. (And this only picks non-false values — `cond and false or x`
always lands on `x`.) Method names are camelCase: `anim:IsPlaying` is an
error, and the animator will suggest the spelling it thinks you meant.

**Events → functions.** Put a ⚑ event on a clip in the **✎ Animating** tab and
name a function; when the playhead crosses it during Play, that function is
called (with the node) on every script attached to the controller's node that
defines it.

---

## 10. Particles: `node:particles()`

Any node with a **Particle System** component exposes a particle handle, so
scripts can fire and stop effects on cue — muzzle flashes, footstep dust,
thruster plumes, pickups. See `docs/subsystems/particles-vfx.md` for authoring
effects on the ✱ Particles timeline.

```lua
function update(node, dt)
  local p = node:particles()

  -- one-shot burst on each shot (re-fires even mid-play):
  if input.clicked(0) then p:restart() end

  -- a continuous effect that follows a condition:
  local jet = find("Thruster"):particles()
  if input.key("w") then jet:play() else jet:stop() end

  if p:isPlaying() then log("smoke: " .. p:alive() .. " alive") end
end
```

| Call | What it does |
|---|---|
| `p:play()` | start emitting if idle (spawns a fresh instance); no-op if already playing |
| `p:stop()` | stop + despawn — the live particles vanish |
| `p:restart()` | re-spawn from `t=0` (re-fire a one-shot burst) |
| `p:setIntensity(i)` | live emission scale 0..~2 — throttle a plume without touching the asset |
| `p:setBeamEnd(x, y, z)` | aim every **Beam** track's endpoint at a WORLD point (converted to effect-local, so the beam tracks the target as the node moves) |
| `p:setBeamControl(x, y, z)` | bow every **Beam** track toward a WORLD control point: the ribbon curves from the emitter to its end and passes halfway to the point (a rope's sag, a tether's bow); `p:setBeamControl()` puts back the authored one, or straight |
| `p:setVolume(v)` | fill `v` times the effect's authored emission shape; particle size, count, speed and brightness stay as authored, so one mark fits a tuft or a tree. Kept across a restart |
| `p:isPlaying()` | is an instance emitting/ageing right now |
| `p:alive()` | live particle count across the effect's tracks |
| `p:asset()` | the effect asset key this node references, or `nil` |

> Handles work cross-node: `find("Campfire"):particles():stop()`. A node's
> **Play on start** flag is also scriptable —
> `node:getcomponent("ParticleSystem").play_on_start = 1`.

### `spawnEffect` — fire a one-shot at a world point

For hits, pickups, footstep poofs — effects that aren't tied to a node — spawn
one anywhere in the world and forget it. It plays once and despawns itself:

```lua
function update(node, dt)
  if input.clicked(0) then
    local h = raycast(node.x, node.y, node.z, fx, fy, fz, 100)
    if h then spawnEffect("vfx/Impact", h.x, h.y, h.z) end
  end
end
```

`spawnEffect(key, x, y, z)` — `key` is the effect asset (project-relative, no
`.vfx.ron`); the position is world space. Author it as a **one-shot** effect on
the ✱ Particles timeline so it ends cleanly. That's the whole loop: design it on
the timeline → `spawnEffect` it from gameplay.

The full form, `spawnEffect(key, pos, opts)`, turns it too. `normal` is the
effect's +Y (a ring lies across it, a cone fires along it), and `forward` is
its +Z, made square to the normal: the turn about the normal, which a round
puff does not need and an Edge, a Box or a leaning cone does.

```lua
-- spray along the lip of a waterfall. The Edge runs along the effect's own X,
-- square to forward: point forward downstream and the line lies along the lip
spawnEffect("vfx/LipSpray", lipPoint, { normal = vec3(0, 1, 0), forward = downstream })
```

A forward along the normal says nothing about the turn and is ignored.

---

## 11. Audio: `audio.play`, `node:sound()` & the mixer

Playing a sound needs nothing but a clip path — no prefab, no source node, no
spawn-then-get-component dance:

```lua
audio.play("audio/ding.ogg")                          -- flat 2D (UI, stingers)
audio.play("audio/hit.ogg", h.x, h.y, h.z)            -- 3D at a world point
audio.play("audio/engine.ogg", carNode, {loop = true}) -- follows the node
```

Sounds default to **spatial**: they attenuate with distance and pan toward
where they are relative to the active camera. Every knob rides in the options
table (all optional):

```lua
local s = audio.play("audio/roar.ogg", bossNode, {
  volume = 0.8,             -- linear, 1 = as authored
  pitch = 1.1,              -- playback rate (also shifts pitch)
  mode = "Spatial",         -- "Distance" = attenuate only · "Flat" = plain 2D
  falloff = "Inverse",      -- "Linear" · "Exponential"
  minDistance = 2,          -- full volume inside this range
  maxDistance = 50,         -- silent past this range
  track = "SFX",            -- mixer track to route through (default Master)
  endBehavior = "Destroy",  -- "Stop" (default) · "Destroy" · "Loop"
})
```

`audio.play` returns a **sound handle**, live until the sound ends:

| Call | What it does |
|---|---|
| `s:stop()` | fade out (a few ms — never clicks) and end |
| `s:stop{ fade = 2 }` | fade out over 2 s, then end (see streaming and fades below) |
| `s:pause()` / `s:resume()` | freeze / continue playback |
| `s:setVolume(v)` / `s:setPitch(v)` / `s:setPan(v)` | live tweaks |
| `s:setTrack("Music")` | re-route through another mixer track |
| `s:setPosition(x, y, z)` | move the emitter (stops following a node) |
| `s:seek(secs)` | jump the playhead |
| `s:isPlaying()` / `s:position()` | playback state |
| `s:isLoading()` | its clip is still being read (see below) |
| `s:audible()` | the gain reaching the listener: volume × distance falloff (0..1 at volume 1); 0 while loading, paused or ended |

The first time a clip is played, its file is read and decoded in the
background, and the sound starts once that is done: a frame later for a
sound effect, longer for a long music file. Until then it already reads as
playing, from 0 seconds, and `s:isLoading()` is true; seeking, pausing,
volume and `stop()` all apply when it starts. When a sound has to start on
the frame it is asked for, read it in ahead of time on a menu or a loading
screen:

```lua
audio.preload({ "audio/hit", "music/level1.ogg" }, function(failed)
  ready = true            -- `failed` lists any clip that could not load
end)
```

A preloaded clip is kept until it has been played. After that, clips nothing
is playing are kept while they fit in 64 MB, and the least recently played
goes first. A dropped clip is read again the next time it plays.
`assets.preload` takes sound files too, beside models.

`audio.duration(clip)` is a clip's length in seconds, or nil until it has
been read: asking about a clip nothing has played or preloaded starts the
read, so it answers a frame or so later, and once known the length stays
known for the play session. It replaces a length typed into a script by
hand:

```lua
local line = audio.play("audio/vo/line_04.ogg")
local secs = audio.duration("audio/vo/line_04.ogg")   -- nil on the first frame of a cold clip
if secs then after(secs + 0.3, nextLine) end
```

### Long music: streaming, fades and crossfades

A clip longer than a minute is **streamed**: decoded from its file a piece at
a time as it plays, in about half a megabyte, instead of all of it up front. A
14-minute track decoded whole is about 300 MB, and a crossfade holds two. A
shorter clip is decoded whole as before, so a sound effect played twenty times
at once still costs one copy. You do not have to do anything for this; it
sounds the same either way, loop point included. To decide yourself:

```lua
audio.play("music/area1.ogg", { stream = true })   -- stream any clip
audio.play("audio/alarm_long.ogg", { stream = false }) -- always decode whole
```

A streamed sound seeks like any other. Played and sought on the same frame, it
starts at that place rather than at the top — which is how to bring a track
back where the player left it:

```lua
local track = audio.play("music/area1.ogg", { loop = true, fadeIn = 1 })
track:seek(savedPosition)     -- read from s:position() when it was stopped
```

Every sound can **fade**. The fades run on the mixer's own clock, not the
game's, so music keeps fading under a pause menu and through a slow frame:

```lua
local s = audio.play("music/boss.ogg", { loop = true, fadeIn = 2 })  -- rise over 2 s
s:stop{ fade = 3 }                                                    -- fall over 3 s, then end
```

`audio.crossfade(from, clip, seconds [, opts])` changes music in one call: the
new clip fades in over `seconds` while `from` fades out over the same time and
stops. Both fades start on the same sample, the moment the new clip can play,
so a clip still being read never leaves a gap — the old one plays on at full
until then. `from` can be nil (just a fade in). It takes `audio.play`'s
options apart from placement (a crossfade plays flat) and `fadeIn`:

```lua
music = audio.crossfade(music, "music/cave.ogg", 3, { loop = true, track = "Music" })
```

Fades are equal-power by default (a quarter sine up, a quarter cosine down),
which keeps the loudness steady while two different pieces overlap.
`fadeCurve = "linear"` on `audio.play` / `audio.crossfade`, or
`curve = "linear"` on `stop{}`, draws a straight line instead: right for two
takes of the same music, whose amplitudes then sum to exactly one.

In a browser build every clip is decoded whole: the page has no thread to
decode on while it plays. `stream = true` is accepted there and decodes
whole.

`s:audible()` (and `node:sound():audible()`) is the gain the listener gets
from a sound, the same number the mixer plays it at before its track's fader:
its volume times the distance falloff. A caption that fades with distance, or
a guard that "hears" a footstep above 0.1, reads it rather than copying the
falloff maths.

`endBehavior = "Destroy"` on a node-following sound despawns that node when
the sound finishes — spawn a node, hang a sound on it, and it cleans itself up.

### Voice groups: a budget for sounds that come in crowds

Splashes, impacts and footsteps are fired by physics, and physics does not
count. Give those sounds a **group** and the group a **limit**, and the mixer
keeps the ones that matter:

```lua
audio.limit("splash", 8)                     -- once, e.g. in start()

audio.play("audio/splash.ogg", x, y, z, {
  group = "splash",
  priority = big and 2 or 0,                 -- default 0; higher matters more
})
```

When the group is full, a new sound takes the place of the voice that ranks
lowest: the lowest `priority`, then the quietest at the listener (its volume
times its distance falloff), then the oldest. That voice fades out over a few
milliseconds, exactly as `s:stop()` would. A new sound that ranks below every
voice the group is playing is dropped instead, and its handle reads as
finished.

`audio.limit(group, nil)` lifts the cap, and lowering one below what is
playing fades the extras out. `audio.groupCount("splash")` is how many voices
the group is playing, as the mixer last counted them (a sound asked for this
frame shows up a frame or so later). A limit holds until Play stops. A play
session can name up to 64 groups; a sound in a group past that plays
ungrouped. Sounds with no group are never counted and never replaced, so a
game that names no groups plays exactly as before.

### Distance dulls a sound: `airAbsorption` and `lowpassFalloff`

Far away, a sound loses its highs before it loses its loudness: thunder
rumbles, a distant waterfall hisses less than a near one. Two `audio.play`
options make the mixer do that from the distance it already knows, every
few milliseconds, as the sound or the listener moves:

```lua
audio.play("audio/waterfall.ogg", fallNode, {
  loop = true, maxDistance = 400,
  airAbsorption = 0.02,                        -- past minDistance: 20 kHz / (1 + k × metres)
})

audio.play("audio/horn.ogg", x, y, z, {
  lowpassFalloff = { near = 12000, far = 600 }, -- Hz at minDistance → Hz at maxDistance
})
```

- `airAbsorption = k`: inside `minDistance` nothing is cut; past it the
  cutoff falls as `20000 / (1 + k × metres past minDistance)`. 0.02 dulls a
  sound across a field (about 4 kHz at 200 m), 0.2 is thick fog or rain.
- `lowpassFalloff = {near = Hz, far = Hz}`: `near` at `minDistance`, `far`
  at `maxDistance`, and evenly in pitch in between (halfway along the range
  is the geometric mean, which is how the ear hears it).

With both, or with a sound's own `lowpass` (`s:setLowpass`) as well, the
lowest cutoff wins: one filter on the sound, never two stacked. Only a sound
in the world has a distance: a flat sound (no position, or `mode = "Flat"`)
is never dulled by either. Both are off unless named.

### Muffle the world, not the cockpit: `audio.setWorldLowpass`

Under water, or in a vacuum suit, the world outside goes dull while the
breath in the helmet and the beeps in the cockpit stay crisp. One call
sets the listener's medium, and one option marks what is heard inside:

```lua
audio.play("audio/breath.ogg", diver, { loop = true, listenerSpace = true })
audio.play("audio/sonar.ogg", sub, { listenerSpace = true })

function update(node, dt)
  audio.setWorldLowpass(camera.y < seaLevel and 600 or 0)   -- 0 / nil = clear air
end
```

`audio.setWorldLowpass(hz)` puts a low-pass at `hz` on every sound out in the
world: placed at a point or on a node, and not flat. A sound played with
`listenerSpace = true` passes it by, and so does a flat one (music, UI,
stingers), which is not in the world to begin with. The change glides over a
few milliseconds, so flipping it on the frame the camera goes under never
clicks; to ease in over a second, call it every frame with a moving value.
It holds until Play stops.

How the low-passes compose:

- On each sound, its own `lowpass` (`s:setLowpass`), its distance low-pass
  (`airAbsorption`, `lowpassFalloff`) and the world low-pass are one filter
  at the **lowest** of their cutoffs. A sound behind a wall under water is
  as dull as the duller of the two, not doubly so.
- A track's `audio.track(name):setLowpass(hz)` is a separate filter on the
  whole bus, after the sounds are mixed and after the track's effects, so it
  stacks on top. That is still the tool for a whole bus (dull the music when
  the pause menu opens); the world low-pass is the one that tells the world
  from the cockpit.

### The Audio Source component

For authored emitters (ambient loops, music zones, alarm props), add an
**Audio Source** in the Inspector (➕ Add Component): pick the clip, spatial
mode, falloff, distances, mixer track, end behavior, and **Play on start**.
Scripts drive it through `node:sound()`:

```lua
local alarm = find("Alarm"):sound()
alarm:play()                     -- restart its clip
alarm:setClip("audio/alarm2.ogg")
alarm:pause()  alarm:resume()  alarm:stop()
if alarm:isPlaying() then log(alarm:position()) end
```

Its tunables mirror live through `getcomponent` (numbers only, like every
component):

| field | Meaning (Inspector: ♪ Audio Source) |
|---|---|
| `volume` | linear volume 0..2 |
| `pitch` | playback rate (0.5 = octave down) |
| `pan` | stereo pan −1..1 (Flat mode) |
| `minDistance` / `maxDistance` | the falloff range |
| `playOnStart` | 1/0 — play when Play starts |
| `mode` | 0 = Spatial · 1 = Distance · 2 = Flat |
| `falloff` | 0 = Inverse · 1 = Linear · 2 = Exponential |
| `endBehavior` | 0 = Stop · 1 = Destroy · 2 = Loop |

```lua
node:getcomponent("AudioSource").volume = 0.3   -- live while playing
```

### The mixer

Everything audible routes through the **🎧 Mixer** tab: named tracks with a
fader, pan, mute/solo, an effect chain (parametric EQ with a draggable curve,
delay, reverb, chorus, flanger, phaser, pitch shift, compressor, limiter,
distortion, utility), and routing — tracks can output into other tracks
(e.g. `Footsteps → SFX → Master`). The graph saves with the project
(`project.ron`); anything that doesn't name a track plays on **Master**.

Scripts get live control that reverts when Play stops:

```lua
audio.track("Music"):setVolume(-12)   -- duck music (fader dB)
audio.track("SFX"):setPan(0.2)
audio.track("Master"):setMuted(true)
audio.stopAll()                       -- silence everything
```

Clips are plain files under `assets/audio/` (`.wav`, `.ogg`, `.mp3`,
`.flac`) — double-click one in the Assets browser to preview it. Clip
references are project-relative paths (`"audio/hit.ogg"`; the extension may
be omitted).
