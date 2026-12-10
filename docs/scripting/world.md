# Maths & the world

Vectors, terrain, water, scattered props, decals, weather, and orbital time.

Part of the [scripting guide](../scripting.md) · [every call, as a reference](../lua-api.md)

## Contents

- [19. Vectors & math: `vec3`, `vec2`, `distance`](#19-vectors-math-vec3-vec2-distance)
- [22. Terrain: `terrain.sculpt`, `dig` & queries](#22-terrain-terrainsculpt-dig-queries)
- [22a. Water: volumes, buoyancy & `water.*`](#22a-water-volumes-buoyancy-water)
- [22b. Scatter: thousands of props from a seed](#22b-scatter-thousands-of-props-from-a-seed)
- [22c. Decals: marks on the world's surfaces](#22c-decals-marks-on-the-worlds-surfaces)
- [22d. Weather: wind & lightning](#22d-weather-wind-lightning)
- [25. Space: orbits, gravity & time-warp](#25-space-orbits-gravity-time-warp)

---

## 19. Vectors & math: `vec3`, `vec2`, `distance`

Real vector **values** with operators — not just x/y/z triplets:

```lua
local dir = (target.pos - node.pos):normalized()
node.pos = node.pos + dir * params.speed * dt
```

| | |
|---|---|
| `vec3(x, y, z)` / `vec3(s)` / `vec3()` | make one (splat / zero); `vec3(other)` copies |
| `a + b`, `a - b`, `v * 2`, `v / 2`, `-v`, `a == b` | operators |
| `v:length()`, `v:lengthSquared()`, `v:normalized()` | measure / unit |
| `a:dot(b)`, `a:cross(b)`, `a:lerp(b, t)`, `a:distance(b)` | the classics |
| `v:flatten(up)` | project onto the plane ⟂ `up`, renormalised — ["on any planet"](#32-on-the-ground-on-any-planet--flattenup) |
| `v:withX(n)`, `v:withY(n)`, `v:withZ(n)` | the same vector with one component replaced — [prefer these to `v.x = n`](#two-vectors-and-which-one-your-project-uses) |
| `v:rotatedY(rad)`, `v:rotatedAround(axis, rad)` | spun about +Y, or about any axis |
| `v:towards(other, maxDelta)` | step toward, never overshooting |
| `v:angleTo(other)` | the unsigned angle between two directions (0, never NaN) |
| `vec2(x, y)` | the 2D version (UI/screen math; same surface, no cross) |
| `node.pos` | the node's position **as** a vec3 — read/write |

`distance(a, b)` is a global that takes vectors, plain `{x=, y=, z=}` tables,
or **node handles** — `distance(node, player)` just works. There's also a raw
form: `distance(x1,y1,z1, x2,y2,z2)`.

Everything that *accepts* a vector accepts anything with numeric `x/y/z`
fields — vectors, tables, nodes — so there's never a conversion dance.

### Two vectors, and which one your project uses

Project Settings has a **Script vec3** choice (⚙ tab → **Scripting**), saved to `project.ron` as
`script_vec3`. It changes what a `vec3` is made of, and nothing else about
what you write.

| | `exact` | `fast` |
|---|---|---|
| components | 64-bit | 32-bit |
| can be changed in place | yes | **no** |
| allocates | one small object per vector | nothing at all |
| useful out to | the solar system | ~131 000 units from the origin |

**Every project that existed before this setting is `exact`**, written into its
`project.ron` the first time it is opened so it can never drift. New projects
start at `fast`. Nothing changes under a game that has already shipped.

`fast` is Luau's own vector type, which is why it costs nothing to make and
nothing to collect. How much that saves depends on how much of a frame's
allocation is vectors, and the answer is often less than it feels: on one
shipped game, switching moved per-frame allocation by 2%. `floptle run --alloc`
says what each script allocates — measure before switching for speed. The
price is precision: past about 131 000 units from the origin, 32-bit
components can no longer resolve a centimetre, and positions start to jitter.
If a project crosses that line the engine says so in the Console, once per
script, naming the setting — you will not have to work it out from the
symptom. A game whose world is bigger than that wants `exact`, and so does one
that keeps real distances in script (a solar system, a galaxy map).

**The one thing you write differently** is changing a component. A `fast`
vector cannot be assigned into:

```lua
-- Works in exact, RAISES in fast:
v.x = 0

-- Works in both, and is the better habit either way:
v = v:withX(0)
```

`withX` / `withY` / `withZ` exist in both modes, so you can write it this way
today and switch whenever you like. `node.x = …` and the other node fields are
untouched by any of this — a **node** is still mutable in both modes; it is the
vector *value* that is not.

To find out what a project would have to change:

```sh
floptle lint --vec3
```

It lists every component assignment and every `type(v)` check, with the line
and the fix, and exits non-zero if there is anything to do. It is a textual
scan rather than a type checker, so it cannot promise it found everything —
but a mutation it misses raises in `fast` rather than passing silently.

### The node's own vectors

| | |
|---|---|
| `node.pos` | position (read/write) |
| `node.vel` | the body's velocity (read/write) — one write, not three |
| `node.up` | the body's up (−gravity): Y on flat ground, **radial** on a planet |
| `node.forward` | facing, from the rotation (−Z forward, matching the camera) |
| `node.right` | the node's +X axis |
| `node.size` | the whole scale as a vec3 (`node.scale` stays the uniform one, and takes a vec3 too) |

```lua
-- a jump in whatever direction "up" means where the player is standing
if node.grounded and input.action("jump") then
  node.vel = node.vel + node.up * params.jump
end

-- camera-relative movement, without a line of trigonometry
local mx, my = input.axis2("move")
node.pos = node.pos + (node.right * mx + node.forward * my) * params.walk * dt
```

The scalar spellings (`node.vx`, `node.up_x`, `node.scale_x`) still work and
always will — they're just not what the docs teach any more.

### `math.*` — the arithmetic you were writing by hand

| | |
|---|---|
| `math.clamp(x, lo, hi)` · `math.saturate(x)` · `math.sign(x)` | the everyday three |
| `math.round(x [, step])` | nearest whole, or nearest multiple (`round(x, 0.25)` snaps to quarters) |
| `math.lerp(a, b, t)` · `math.mix(a, b, t)` | blend — **unclamped** / clamped |
| `math.inverseLerp(a, b, x)` · `math.remap(x, a, b, c, d)` | the inverse, and range→range |
| `math.smoothstep(a, b, x)` | 0..1 with eased ends |
| `math.approach(cur, target, maxDelta)` | move toward without **ever overshooting** — pass `rate * dt` |
| `math.wrapAngle(a)` · `math.deltaAngle(a, b)` | fold into (−π, π] · the **short** way round |
| `math.approachAngle(cur, target, maxDelta)` | "turn to face", correct across the seam |
| `math.pingPong(t, len)` | 0 → len → 0, forever |
| `ease(a, b, rate, dt)` | frame-rate-independent exponential ease — numbers **or** vectors |
| `smoothDamp(cur, target, vel, time, dt)` | → `value, vel` — a critically-damped spring, with momentum |

```lua
-- a turret that turns the short way and never overshoots
node.yaw = math.approachAngle(node.yaw, wanted, params.turn_rate * dt)
-- fade something out with distance
local alpha = math.remap(distance(node, player), 5, 25, 1, 0)
```

### `table.*` — lists without the bookkeeping loop

| | |
|---|---|
| `table.map(list, fn)` · `table.filter(list, fn)` · `table.reverse(list)` | new lists (never mutates) |
| `table.find(list, fn)` | → `value, index` — takes a **predicate** |
| `table.indexOf(list, v)` · `table.count(t [, fn])` · `table.sum(list [, fn])` | look up / tally |
| `table.keys(t)` | keys as a **sorted** list (raw `pairs` order isn't reproducible) |
| `table.copy(t)` · `table.extend(dst, src)` | shallow copy · append in place |

```lua
local ready = table.filter(ships, function(s) return s.fuel > 0 end)
local total = table.sum(ready, function(s) return s.fuel end)
local names = table.concat(table.map(ready, function(s) return s.name end), ", ")
```

---

### Seeded randomness & noise

For gameplay that must **reproduce** — loot rolls, procedural scatter, anything a
server might replay — use the engine's deterministic stream instead of
`math.random`:

```lua
local r = rng(42)                 -- same seed = same sequence, every machine
local roll = r:next()             -- [0, 1)
local dmg  = r:range(4, 9)        -- [4, 9)
local n    = r:int(1, 3)          -- 1, 2 or 3
local item = r:pick({"sword", "bow", "wand"})

-- Terrain-style variation (identical numbers to the Rust generators):
local h = math.fbm(x * 0.05, 0, z * 0.05)      -- ≈ -1..1, 4 octaves
local v = math.noise(x, y, z, 7)               -- one octave, seed 7
```

---

## 22. Terrain: `terrain.sculpt`, `dig` & queries

Terrain is **runtime-editable**: the same sparse SDF field the editor's Sculpt
brush writes is exposed to scripts, and an edit lands the **same tick** — the
drawn surface, the physics collider, and the sun-shadow field all update
together, so the tick that dug the hole also falls into it.

All coordinates are **world space**. Edits target the nearest terrain surface
to the given point; a call far from every terrain is a safe no-op.

```lua
-- Dig where the player aims (LMB), raise with RMB.
function update(node, dt)
  local yaw, pitch = input.aimYaw(), input.aimPitch()
  local cp = math.cos(pitch)
  local dx, dy, dz = -math.sin(yaw) * cp, math.sin(pitch), -math.cos(yaw) * cp
  local h = raycast(node.x, node.y + 1.0, node.z, dx, dy, dz, 30, node)
  if h then
    if input.button(0) then terrain.dig(h.x, h.y, h.z, 2.5, 0.8) end
    if input.button(1) then terrain.sculpt(h.x, h.y, h.z, 2.5, 0.8, "raise") end
  end
end
```

| call | effect |
|---|---|
| `terrain.sculpt(x,y,z, radius [, strength [, mode [, opts]]])` | sculpt: mode `"raise"` (default), `"lower"`/`"dig"`, `"smooth"`, `"flatten"`; strength 0–1; `opts.normal` = the plane `"flatten"` levels to (below) |
| `terrain.dig(x,y,z, radius [, strength])` | sugar for `sculpt(..., "lower")` |
| `terrain.paint(x,y,z, radius, r,g,b [, strength])` | recolor the surface (0–1 colors) |
| `terrain.paintTexture(x,y,z, radius, slot)` | paint a palette texture slot (1-based; 0 clears) |
| `terrain.query(x,y,z)` → `d` | signed distance to the nearest terrain surface (negative = inside rock); `nil` with no terrain |
| `terrain.slotAt(x,y,z)` → `slot` | the texture-palette slot at a point — *what the rock is made of*; `nil` where untextured |
| `terrain.slotCount()` → `n` | how many slots the texture palette has |
| `terrain.slotMaterial(slot)` → `table` | the slot's own Material, in `node:setMaterial`'s keys; `nil` when it draws with its terrain's |
| `terrain.setSlotMaterial(slot, opts)` | give a slot a Material of its own (keys laid over the one it has); `nil` gives it back to its terrain's. A run's sets are undone on Stop |
| `terrain.setSlotFriction(slot, f)` | how slippery ground painted with the slot is, for bodies and tyres alike: 0.1 is ice, 1 ordinary. It replaces the terrain's `node:setSurfaceFriction` where that slot is underfoot; `nil` gives the slot back to it. Lasts until Play stops |
| `terrain.slotFriction(slot)` → `number` | what `terrain.setSlotFriction` set; `nil` for a slot that grips as its terrain does |
| `terrain.height(x, z)` → `y` | world Y of the highest surface under (x,z); `nil` if none |
| `terrain.surfaceBelow(points, dirs [, maxDist [, opts]])` → `dists [, flags]` | the ground along a direction for many points in one call, off the field: a water sim's flood front, scatter, footprints (below) |
| `terrain.yields()` → `list` | the reports for edits that have **landed** since the last call (drained) |

### Many ground queries at once

`terrain.surfaceBelow` answers for thousands of points in one call, read off
the ground's own field (so it sees ground no collider covers yet). `points` is
a buffer of f32 x, y, z triples or a list of vec3s. `dirs` is one vec3 for
every point, one per point the same way, or `{ toward = centre }` for each
point's own way to a planet's centre. Each answer is how far along its
direction the surface is: positive below the point, negative when the point is
in the ground (the surface is above it), NaN when there is none within
`maxDist` (default 1000), or the ground there is not made yet.

Points given as a buffer answer as a buffer of f32s, written into `opts.out`
when that is a buffer big enough, so a game that asks every frame makes no
garbage. `opts.flags = true` adds a second answer, one value a point: 0 for
made ground, 1 for stand-in ground that may still move (`terrain.ready`), 2 for
ground not made at all.

```lua
-- where the ground is under each cell of a flood front, down toward the planet
local out = buffer.create(n * 4)
local d = terrain.surfaceBelow(cells, { toward = planet.pos }, 50, { out = out })
for k = 0, n - 1 do
  local dist = buffer.readf32(d, k * 4) -- NaN: no ground known there
end
```

### Which way "flat" is

`"flatten"` pulls the ground toward a plane through the point, over a disc of
`radius` in that plane. On a flat landscape the plane is level (the terrain's
own up). On a planet it is the **radial up at the point**, so a landing pad or
a building site is level with the ground under it at any latitude. To level to
something else, a slope or a building's own floor, pass the plane's normal in
world space:

```lua
terrain.sculpt(p.x, p.y, p.z, 6, 1, "flatten", { normal = building:worldUp() })
```

Edits land at most 64 a frame. A game that queues more (a few hundred small
patches while a base is built) sees them land over the next frames, in the
order it asked; none are dropped until over 4,000 are waiting. Each edit also
costs a remesh of the ground it touched, so one flatten the size of a
footprint is far cheaper than a grid of small ones. The time edits cost is
counted in `perf.ms("terrain")`.

### What a dig removed

`sculpt` and `dig` return an **id**, not a result — the edit is queued and
applied after the script pass, so nothing has been dug yet at the moment they
return. The measured report arrives through `terrain.yields()` on a later frame,
carrying that id:

```lua
local pending = {}

function update(node, dt)
  if input.pressed("mouse1") then
    local h = raycast(cam, dir, 50)
    if h then pending[terrain.dig(h.x, h.y, h.z, 2.0)] = true end
  end
  for _, y in ipairs(terrain.yields()) do
    if pending[y.id] then
      pending[y.id] = nil
      for slot, volume in pairs(y.slots) do
        inventory.add(ORE[slot], volume)       -- what it was, and how much
      end
    end
  end
end
```

Each report is `{ id, removed, added, untextured, slots = { [slot] = volume } }`,
in **world cubic units**. `removed == untextured + sum(slots)`, so a caller can
check its own arithmetic, and the volumes are additive: sum them over a shaft and
you get the volume that actually left the field — a careful shaft and a sloppy
cavern differ by the truth rather than by the number of dabs. An edit that moved
nothing reports zero rather than not reporting, so "I dug air" is
distinguishable from "the report hasn't arrived".

Notes:

* Edits during Play are **simulation state**: Stop restores the authored
  terrain exactly, like every other play-mode change.
* Radius is clamped (≤ 64) and edits cap at 64 per frame — a runaway loop
  warns instead of freezing the frame.
* **Multiplayer**: edits apply on the machine that runs them, and the ops are
  deterministic — the same call produces the same field everywhere. Until
  replicated terrain ships, run edits **server-side** and mirror them with an
  RPC that repeats the call on clients (`net.rpc("dig", {x=…}, …)` →
  `onRpc.dig` calls `terrain.dig` locally). The local test harness (ghost
  client) doesn't support terrain edits yet and will say so in the Console.

---

## 22a. Water: volumes, buoyancy & `water.*`

A **Water Volume** node is a body of water the engine simulates: things float
in it, are dragged by it, and the world goes murky when the camera is under it.
Add one from the Inspector's type menu (`≈ Water Volume`).

Two shapes:

- **Sea** — a sphere about the node. A planet's ocean: "up" is different at
  every point on it, which is why this is not a very large flat pool.
- **Pool** — an oriented box. A lake, a tank, a flooded room. Rotate the node
  and the surface tilts with it. Its **sides are walls**: standing beside a pool
  at the same height as its water is not standing in it.

### What the engine does

**Buoyancy** is Archimedes, per shape. Whether a thing floats is its own
density against the water's — mass over volume, both of which the engine
already knows — so a wooden crate bobs and a lead ball sinks with no flags to
set. On an assembly the push is applied at **each part's own position**, so a
hull that lands flat floats and the same hull nose-down sinks its nose and
rights itself. A single force at the centre of mass would give you a craft that
bobs but never rights itself.

**Density is in your game's mass units per cubic metre.** The engine has no
kilograms of its own: a volume's `density` and a body's `mass` are compared
directly, so they have to be written in the same units. With masses in
kilograms, fresh water is 1000 and sea water 1025; with masses in tonnes they
are 1.0 and 1.025. A body 50 times lighter or heavier than the water it
displaces gets a Console warning once per Play for each kind of body (by its
name) in each volume, naming the body, the volume, and the mass at which it
would float half under.

**Density 0 holds nothing up.** A volume of density 0 applies no buoyancy and
is never warned about: use it for water that is there for its look (the tint
and the murk under the surface) and for `water.at` and `water.depthAt`, in a
game that floats things itself. Set its **drag** to 0 as well and it moves
nothing at all.

**Drag is quadratic**, which is what makes a gentle touchdown float and a
60 m/s belly-flop stop hard without either being a special case.

**Underwater** replaces the scene's fog with the volume's tint and visibility.
Because it goes through the one fog channel every draw path already reads,
meshes, terrain, SDF matter and particles go murky *together* rather than one
of them staying crisp. It works in the editor viewport too, so tuning the tint
isn't guesswork.

**Frozen** is a state, not a second system. A frozen sea applies no buoyancy,
no drag and no underwater look; add a `Collidable` surface and it becomes
walkable ground. A script can thaw it.

### What a script does

The engine floats things. What being *wet* means — swimming, drowning, a
flooded engine, a gauge going red, the music ducking — is the game's, and all
of it is the same question with different answers:

```lua
local d = water.depthAt(node.pos)          -- metres below the surface, 0 in air
if d > 0 then
  swimming = true
end
```

```lua
-- The detailed answer, when you need more than the depth.
local w = water.at(node.pos)
if w then
  -- w.depth, w.density, w.frozen, w.node, and w.up — the direction OUT of the
  -- water, which is radial on a sea and NOT −gravity in a tilted tank.
  node.vel = node.vel + w.up * (kick * dt)
end
```

| Call | Answers |
| --- | --- |
| `water.depthAt(x, y, z)` | metres below the surface; `0` in air. Takes a vec3 or a node too. |
| `water.at(x, y, z)` | `nil` in air, else `{depth, density, frozen, node, up, flow, normal, wave}` (`volume`, not `node`, for water a script declared). |
| `water.isUnderwater(x, y, z)` | the yes/no, when that's all you wanted. |
| `water.setFrozen(node, on)` | freeze or thaw a volume. |
| `water.volumes()` | every water node in the scene. |
| `water.flowAt(x, y, z)` | the water's velocity there, m/s; zero in still water. |
| `water.addVolume{...}` | declare a lake, a heightfield, a river or simulated water no node carries; returns an id. |
| `water.surface(id [, {cells, colors, fixed, buffers, tile}])` | its surface as the arrays `mesh.build` takes, in the parent's frame. `colors` adds depth, flow and foam per vertex; `fixed` keeps every grid point a vertex, ready for `mesh.update`. |
| `water.surfaceChanged(id)` | whether the surface moved since `water.surface(id)` last took it. |
| `water.setLevel(id, level)` | move its surface in place: a lake's radius, a heightfield's or a sim's held level, a river's first point's height. |
| `water.setLevels(id, levels)` | a heightfield's levels, one per point. |
| `water.levelOf(id)` | its level now. |
| `water.hold(id, cells, level [, group])` / `water.release(id, cells)` | hold a sim's points at a level, or let them go. |
| `water.exchanged(id)` | what each group of held points gave the water since the last ask, m³. |
| `water.filled(id)` | what each group gave to fill the ground under newly held points, m³, kept out of `exchanged`. |
| `water.endFill(id [, group])` | end a group's fill now: from here on what it gives is `exchanged`. |
| `water.stats(id)` | what a simulated volume's step cost last frame (`ms`), what it holds, and why its tiles are awake. |
| `water.tiles(id)` | a tiled sim's wet tiles, each with a serial that moves when its surface really has. |
| `water.state(id)` | a tiled sim's wet points, for a save (`addVolume{ state = ... }` starts from it). |
| `water.addWater(id, at, m3)` / `water.setSpring(id, at, rate)` | add or take water at a point; a spring changed while it runs. |
| `water.splashes()` | what entered or left water since the last call. |
| `water.setSlam(volume, k)` | the impulse a fast entry meets. |
| `water.wet(node)` | seconds since a node was last in water. |
| `water.setSwell(water, waves)` | the waves on a Water Volume node or declared water; `nil` for a still surface. |
| `water.swell(water)` | its waves, each with the speed it travels at; `nil` when still. |
| `water.swellAt(water, pos)` | `offset, normal`: where the swell has moved the still surface's point at `pos`. |
| `water.bindSwell(node, water)` | name the water whose swell a shader on `node` reads. |
| `water.removeVolume(id)` | take it away again. |

A lake on a round world is part of a sphere about the planet's centre, and only
inside its basin — neither a sea nor a box. `water.addVolume` declares one in the
planet's frame, from what `terrain.planetLakes` says:

```lua
for _, lake in ipairs(terrain.planetLakes(opts)) do
  water.addVolume{ shape = "lake", parent = "Planet", center = lake.center, reach = lake.reach,
                    depth = lake.depth }
end
```

It floats crates, lets a crew swim, and turns with the planet. `depth` is how far below the surface its bed lies, so a cave under the lake is dry. From inside it looks like a Water Volume node (`tint = {r, g, b}`, `visibility` in metres to change that; `underwater = false` for no look). To draw it,
`mesh.build(water.surface(id))` on a node at the planet's origin is exactly the
surface `water.at` answers for, ready for a water material (a surface shader can
refract the lake bed with `sceneColor` and `sceneDepth`). The mesh keeps to
the lake's basin: the part of its sphere the centre reaches without crossing the
ground, with a ring past it that runs under the shore, so a lake that spills
toward lower ground is not drawn out over it. A
`shape = "heightfield"` volume is a grid of surface heights over the parent's
x–z plane instead: `origin`, `cell`, `columns`, `rows`, and `levels` (one per
point, `false` for dry ground), with an optional `flow` (x, z per point) for a
river. `current = vec3(...)` adds a current everywhere in it. A `shape = "sim"` volume is water the engine moves: the same grid keys as a
heightfield and a `level` to fill it to. The engine finds the ground under each
point, fills it, and from then on the water flows: dig a pit at a pool's edge
and the pool drains into it, every litre accounted for, while `water.at`,
`water.flowAt` and anything floating follow where it has gone. Drag acts on a
body's velocity relative to the water, so a current carries what floats in it.

A sim can be a river. `springs = { { pos = vec3(...), rate = 2 } }` puts a
spring at the point nearest each `pos`, giving `rate` cubic metres a second.
`roughness` is the bed's Manning roughness: 0 (the default) is still water's
frictionless model, and about 0.035 is a natural river bed, which holds a river
at the depth and speed a real one runs at. `holdEdges = true` holds every edge
point whose ground is below `level` at `level`: the sea or a larger lake beyond
the patch, so a trench dug inland from its shore fills from it and stays full.
Water pouring off the edge of a drop passes no more than a weir would, which is
what keeps a river stable over a cliff.

```lua
local river = water.addVolume{ shape = "sim", origin = vec3(-60, 0, -10), cell = 2, columns = 60, rows = 10,
  level = -1, roughness = 0.035, springs = { { pos = vec3(-58, 20, 0), rate = 3 } } }

for _, f in ipairs(water.falls(river)) do
  -- f.pos: the top of the fall, at the surface; f.dir: which way it pours;
  -- f.width, f.discharge (m³/s) and f.drop (m): size a fall sheet and its mist.
end
```

### Simulated water on a round world

A `shape = "sim"` volume declared with a `center` instead of an `origin` is
laid on a patch of its parent's surface: `center` is a point on the ground
in the parent's frame (the body's centre is the frame's origin), and each
point of the patch has its own up, along the body's radial, so a patch
hundreds of metres across on a small world holds its water level with the
world rather than sagging into the ground on one side and hanging in the air
on the other. Its ground is read from the terrain's own field along each
point's radial (from collision where the parent has no terrain), and read
again where the ground is dug or filled. Ground under a roof is found: a tile
the water reaches is read from the water's own floor beside it, so water runs
on along a tunnel through a hill or into a cave, where reading from above
would find the hill. `level` is a radius from the body's
centre. `flat = true` lays the patch on a flat world instead, its up the
parent's +Y and `level` a height.

The water is stored in tiles of 32 × 32 points, and only where it is: a
patch can be 640 m across at 1.25 m a point (`size = 640, cell = 1.25`) and
cost only the few thousand points a river or a flooded trench wets. Tiles are
made as the water reaches them, sleep once their water is still (a settled
lake costs nothing a step), wake when water beside them moves, when their
ground is dug, or when a script holds or adds water in them, and are
dropped once dry.

"Still" is a tolerance, `stillDepth`, half a millimetre unless you say. A
tile sleeps once its surface has stayed within a quarter of it for a second
with nothing in it moving faster than a millimetre a second: a lake held at its level, a pool
that has found its own, a channel that has filled. Sleeping moves no water,
so the volume is exactly what it was. A held lake that tops up a trickle
still sleeps: water crossing a face counts as moving only where it is not
standing level with a held level (within the tolerance, and flatter than 1
in 2,000 away from the held points themselves), and not when it pours into a
film that soaks it away; a film soaking with nothing feeding it keeps its
tile awake until it is gone. A sleeping tile wakes when the surface
beside it stands more than twice the tolerance off its own, when a held
level moves, when water is added, or when its ground is dug. A river that
keeps running stays awake, as it should. Holding points as they are already
held wakes nothing, so a script can call `water.hold` every frame.

```lua
local trench = water.addVolume{ shape = "sim", parent = "Planet", center = beach, cell = 1.25, size = 200,
  level = false,                                   -- start dry
  held = { { pos = coastPoint, level = seaRadius } } }

water.hold(trench, coastCells, seaRadius, 2)       -- the sea along the coast, counted as group 2
local gave = water.exchanged(trench)[2] or 0       -- m³ the sea gave since the last ask
```

- `level = false` starts it dry; `depths = {...}` (metres per point, a row at
  a time) starts it from a saved or authored state.
- `held = { { pos = vec3 or cell = {i, j}, level =, group = } }` and
  `water.hold(id, cells, level [, group])` hold points' surface at a level
  (a radius on a round world): the sea at a coast, a lake at its live level,
  a river's rows at their surface. `water.release(id, cells)` lets them go.
  `cells` is a list of points in the parent's frame (the point under each),
  or `{i, j}` columns and rows from the patch's corner, counted from 0.
  `water.setLevel(id, level)` moves every held point to `level`.
  A held point is where water comes from or goes to outside the patch: it
  gives or takes at the speed the head across it drives, and a stream that
  runs into one ends there, so a lake held at a few points stands still
  round them.
- `water.exchanged(id)` is what each group of held points gave the water
  since the last ask, m³ (negative: what it took). A lake held at its level
  is a finite reservoir: a breach drains it by what left, and the water
  stops at the sill.
- `water.filled(id)` is what each group gave to fill the ground under newly
  held points, counted apart. Points held over dry ground pour until the
  ground below their level is full: a sim started dry with a lake's points
  held fills the lake's whole footprint from them. That is the water
  reaching the state the holds describe, not anything happening to the lake,
  so it is kept out of `exchanged`: from when a free point is first held,
  what it gives lands in `filled`, until its fill ends. A group's points
  fill their basin together, and their fill ends, looked at once a second,
  at the first of:
  - the basin standing at its level: no water within a metre under the
    group's level rose or fell by more than a quarter of `stillDepth` in the
    second. What it gives then is a steady exchange, a stream it feeds or a
    trickle leaking at a thin edge, so a slow leak never holds a fill open;
  - a second in which the group gave next to nothing;
  - every tile asleep;
  - `fillTime` seconds after the point was first held (`addVolume{ ...,
    fillTime = 60 }`; never, by default);
  - `water.endFill(id [, group])`, for a game that knows its reservoir is
    full (every group when none is given; points held later start a fill
    of their own).

  After that everything is `exchanged`. Moving a held point's
  level does not start a fill again, so a lake lowered by what it gave keeps
  reading as exchange. A breach opened while a group is still filling is
  counted in `filled` with the rest; hold later points in a group of their
  own to keep the two apart. The two together are everything the group gave.
- `solver = "swe"` (the default) moves the water with momentum: a breach
  sends a surge down a channel, a wave runs up a beach. `solver = "pipes"`
  is the cheaper model without momentum, for calm water that only has to find
  its level. Water with momentum always meets at least a smooth bed's drag (a
  Manning roughness of 0.012) whatever `roughness` says, which is what lets a
  shore come to rest. A film thinner than 1 mm reads as dry ground, and one
  thinner than half that stays where it is.
- A channel runs at the depth Manning's formula gives it: for a flow of `q`
  m² a second per metre of width down a slope `S` over a bed of roughness
  `n`, a depth of `(q·n / √S)^(3/5)`, to within a few percent at any cell
  size (0.5 m² a second down 1 in 100 runs 0.32 m deep over `roughness =
  0.03`, and 0.19 m deep over the smooth bed it gets when no roughness is
  given). Standing water is also damped, so that a lake comes to rest instead
  of rocking for hours: a slosh loses a fifth of its speed a second, and so
  does water drifting over a surface flatter than 1 in 2,000. Water running
  steadily down a slope is left to its bed's drag alone.
- `budget` is the most a frame spends stepping it, in milliseconds (1 by
  default). Past it the water runs slow for a moment; the frame does not.
  `perf.counts()` reports `waterAwake` (points in tiles that are moving),
  `waterSolved` (points solved in the frame), `waterTiles` (tiles held) and
  `waterAwakeBy` (why tiles are awake, below), and `perf.parts().waterSim` is
  what the engine spent stepping simulated water in the frame, apart from
  the scripts.
- `water.stats(id)` is one simulated volume's last frame: `{ ms, tiles,
  awakeTiles, awakePoints, solved, wetPoints, volume, filling, awakeBy }`.
  `ms` is what its frame cost (ground read for new tiles, the steps, the
  surface handed back); `filling` the held points still filling;
  `awakeBy` counts awake tiles by why: `surface` (it moved by more than a
  quarter of `stillDepth`), `flow` (water running across a face), `soak` (a
  film soaking with nothing feeding it, or a pool's thin edge still finding
  out whether it is one), `spring`, `woken` (a hold, water added, a dig or
  moving water beside it woke it since its last step) and `settling`
  (nothing: it is counting down the second to sleep). A lake that should be
  asleep says here what keeps it up. nil before its first step.
- `water.state(id)` is its wet points, `{ columns, rows, cells = { i, j,
  depth, ... } }`, for a save; `addVolume{ ..., state = s }` starts from it.
- `water.addWater(id, at, m3)` adds water at a point (takes it, if negative):
  seepage, rain, a pump. `water.setSpring(id, at, rate)` puts a spring there,
  changes it, or at 0 takes it away.
- `minDepth` (1 mm) is the least depth that moves and reads as water, and
  `soak` (metres a second) soaks away films thinner than `soakBelow` (1 cm),
  so a drained channel dries instead of holding a film for good. Only a
  film soaks: the thin edge of a pool, level with deeper or held water
  within 64 points of it, is part of the pool and stays, so a lake does not
  drain through its shore.
- `stillDepth` (0.0005, half a millimetre; 0 to 0.1) is the surface change
  that counts: what a tile's water must stay within to sleep, and what its
  surface must move by for its serial to move. Raise it for a coarse sim
  whose mesh is expensive to rebuild.
- `water.tiles(id)` lists the tiles holding water, each `{ key, serial, i,
  j }`. A tile's `serial` moves only when its surface has moved by more than
  `stillDepth` somewhere in the tile, or its flow by more than 5 cm/s, since
  the serial last moved, so a game rebuilds only the tiles that really
  changed and none for water creeping the last fraction of a millimetre to
  its level. What `water.at`, `water.depthAt` and `water.state` read is
  always the water's own, whatever the serial says.
  `water.surface(id, { tile = key })` is one tile's surface, wet points
  only, and `water.surface(id)` all of them.

### A river as a ribbon

A `shape = "ribbon"` volume is a river laid down as a line of points: the
cheap, authorable river, next to a sim for water that has to find its own
way. Each point is on the water's surface in the middle of the channel, in
the parent's frame, with how far the banks are, how deep it is and how fast
it runs there:

```lua
local river = water.addVolume{ shape = "ribbon", parent = "Planet", points = {
  { pos = spring, halfWidth = 2, depth = 0.8, current = 2.5 },   -- narrow and quick
  { pos = ford,   halfWidth = 5, depth = 0.5, current = 1.2 },
  { pos = pool,   halfWidth = 9, depth = 4,   current = 0.3 },   -- wide, deep and slow
  { pos = mouth,  halfWidth = 6, depth = 2,   current = 0.8 },
} }
mesh.build(water.surface(river, { colors = true }))   -- on a node at the parent's origin
```

- **Between points** the centreline is a smooth curve through every point,
  and the surface height, half-width, depth and current are eased from one
  point's value to the next without ever leaving the range between them: a
  river does not run uphill between two points, and with two points the
  values run straight from one to the other. Up to 4,096 points.
- **`curve = "straight"`** joins the points with straight lines instead, and
  every value runs straight from one point to the next. The curve swings a
  little wide going into a sharp turn (about 3 m on a right angle between
  points 40 m apart); straight lines never leave the line between two
  points, so a river traced point by point down a channel stays in it. Each
  corner is whole: the outside is rounded, the water running round it, and
  the inside banks meet at a point.
- **`current`** is metres a second along the channel towards the next point
  (negative runs back towards the first), following every bend and the
  river's slope. `water.flowAt` and `water.at(...).flow` answer with it, and
  drag carries what floats down the channel at it.
- **`halfWidth`, `depth` and a number `current` on the volume** are what a
  point that gives none of its own takes, so a river of one width is written
  once: `{ shape = "ribbon", halfWidth = 4, depth = 2, current = 1, points =
  { { pos = a }, { pos = b } } }`. A `vec3` `current` is, as for every
  shape, a current everywhere on top.
- **The bed** is a gentle U by default (`bed = "u"`): the full `depth` in the
  middle, three quarters of it halfway to a bank and nothing at the bank, so
  the water shallows to the shore and `colors` shade it so. `bed = "flat"` is
  the same depth from bank to bank: a canal. Below the bed (and half a metre
  of slack for ground that is a little lower than the shape says) there is
  no water, so a cave under a river is dry. Give no `depth` at all and the
  river has no bed.
- **In or out** is decided by the nearest place on the centreline: a point
  is in the river when that place is no further off than the half-width
  there. A bend is whole: no wedge of dry ground on the outside of a turn,
  no strip counted twice on the inside. The river ends square at its first
  and last points.
- **Flat, or round a world: it follows the parent.** With no `parent`, or
  on a node that is not a world (a ship, a building, a level's root), the
  river lies flat in the parent's frame: up is the parent's +Y and a height
  is a `y`. On a parent that is a celestial body it lies round the body: the
  points are positions about the body's centre, as a lake's `center` is, up
  is each point's own radial and a height is a distance from the centre.
  `flat = true` or `flat = false` says which whatever it lies on; say it for
  a body a script made in the same frame it declares the river, which is
  not yet known to be a world.
- **`water.surface(id [, { cells, colors, fixed, buffers }])`** is a strip
  down the channel over exactly the water `water.at` answers for, `cells`
  columns of triangles from bank to bank (4 by default). Its `uvs` are
  metres: u down the channel from the first point, so a shader scrolls its
  ripples along the flow by `uv.x - time * speed`, and v across from the
  middle. `colors` are r = the depth over the bed (metres / 16), g and b =
  the current as flow along the parent's x and z, a = foam where the
  current outruns its waves. The strip's vertices are always the same ones,
  so `mesh.update` takes a new one as it stands.
- **`water.setLevel(id, level)`** raises or lowers the whole river: its level
  (what `water.levelOf` reads) is its first point's height, and every point
  moves by the same amount, so it keeps its slope.

A smooth river that turns tighter than it is wide (a centreline that curves
in less than its half-width) still floats things correctly, but its strip
folds over itself on the inside of the turn; space the points so the bend is
wider than the channel, or make it `curve = "straight"`. Finding the water at a point looks only at the few pieces of the
river near it, so a river of thousands of points costs a floating body what a
short one does.

`water.falls([id])` lists every place simulated water pours off a drop of more
than 1.5 m, in the world, refreshed as the water flows: where a game puts its
waterfall sheets and mist, and takes them away when a fall runs dry.

A declared volume's level can move without removing and adding it again:
`water.setLevel(id, level)` gives a lake a new surface radius, puts every wet
point of a heightfield at `level` (`water.setLevels` sets them one by one),
holds a sim's held points at `level`, so the sim's water flows in or out there,
and moves a river's every point by what brings its first to `level`.
The id and everything else about the volume stay, the physics floats things on
the new level from the next tick, and the call is cheap enough to make every
frame while a pool fills or a lake drains through a breach. `water.levelOf(id)`
reads it back.

```lua
-- A pit beside the lake seeps full over a minute and a half.
local pit = water.addVolume{ shape = "lake", parent = "Planet", center = pitCentre, reach = 6, depth = 4 }
function update(node, dt)
  local l = water.levelOf(pit)
  if l < fullRadius then water.setLevel(pit, math.min(fullRadius, l + dt * 0.03)) end
end
```

Water rides whatever it lies on **tick by tick**: a Water Volume node, or a
volume declared with a `parent`, is put where its node is for every fixed
tick, after the planets move on their rails and again after `fixedUpdate`,
so a lake on a planet orbiting at hundreds of metres a second, a tank a
script lifts in `fixedUpdate` or a pool on a ship's deck floats things exactly
as it would standing still, and `water.at` in `fixedUpdate` answers for that
tick's water. Water on a body the physics moves (a ship, a lift) also moves
with it, so what floats in a deck pool is carried along with the ship.

**Things entering and leaving water.** Each tick the physics already knows
how much of each body, and of each part of an assembly, is under water.
`water.splashes()` hands back every crossing since the last call, oldest
first: the node, the water, where it crossed on the surface, the water's up,
its speed (positive going in), its mass, the face it met the water with and
what it displaces. A body counts once per crossing, and one bobbing at the
surface (slower than 0.5 m/s) not at all, so a splash, its sound, a ripple and
impact damage all read one list. `water.setSlam(volume, k)` makes a fast
entry stop hard, an impulse `k·ρ·v²·area·dt` against its motion while it goes
under that never more than stops it; `water.wet(node)` is the seconds since a
node was last in water, for drips and wet looks.

```lua
for _, s in ipairs(water.splashes()) do
  if s.entering and s.speed > 3 then
    -- s.pos and s.normal place the splash; s.speed and s.mass size it.
  end
end
```

`water.depthAt` and the solver answer from the **same geometry**, so a swim
state can't disagree with the physics floating it — which is exactly what
happened when a game carried its own `seaDepth()` against a sea radius it had
to keep in step with the sphere it drew.

### A swell: waves the water carries

A sea drawn with waves and floated as a flat sheet disagree: the boat sits
level while the water it is drawn in heaves past. So the waves belong to the
water. Give a volume a list of **Gerstner waves** and everything that asks
where its surface is gets the moving one: the solver that floats a hull,
`water.at`, `water.depthAt`, `water.isUnderwater`, a splash, the camera's
own test of being under, and the shader that draws it.

```lua
local sea = water.addVolume{ shape = "heightfield", origin = vec3(-200, 0, -200), cell = 400,
                             columns = 2, rows = 2, levels = { 0, 0, 0, 0 },
  waves = {
    { amplitude = 1.2, wavelength = 60, direction = { 1, 0 },     steepness = 0.8 },
    { amplitude = 0.4, wavelength = 17, direction = { 0.6, 0.8 }, steepness = 0.6, phase = 2.1 },
  } }
water.setSwell(seaNode, { { amplitude = 0.5, wavelength = 30 } })   -- on a Water Volume node; nil stills it
```

| Key | Is |
| --- | --- |
| `amplitude` | metres from the still surface to the crest (0.5). |
| `wavelength` | metres from crest to crest (20). |
| `direction` | the way it travels: `{x, z}` along the water, or a vec3 whose x and z are read (`{1, 0}`). |
| `steepness` | how far a point of the surface moves along the wave for each metre it rises. 0 is a rolling sine; 1 (the default) is the circle a real deep-water wave turns, which sharpens crests and flattens troughs. |
| `speed` | m/s its crests travel. Left out, it travels as deep water carries a wave of its length, `√(g·λ / 2π)` with g = 9.81: long waves outrun short ones. Give it on a world with another gravity. |
| `phase` | where in its cycle it starts, radians (0). |

- **A body of water carries up to 16 waves.** A Water Volume node keeps its
  list in the scene (Inspector → Water Volume → swell); `water.setSwell` on a
  node writes that list. A scene with no waves saves no key for them and
  behaves exactly as it did.
- **The clock is `simTime`.** The surface at a tick is a function of that
  tick's time alone, so a dropped tick, slow motion and a rollback's replay all
  float things on the water they floated on the first time. `water.at` in
  `fixedUpdate` answers for the tick's surface; in `update`, for the frame's.
- **`water.at` says more.** `depth` is under the moving surface, `normal` is
  that surface's normal over the point (a deck can lean with it), `wave` is how
  far the surface stands above its still level there, and `flow` includes the
  water's own motion as a wave passes, which fades with depth. The solver's
  drag is against that motion, so a floating crate rises, falls and surges
  with the swell rather than being held against it.
- **The water carries what floats in it.** A float is a weight on a spring,
  and waves near its own bobbing rate would set it ringing a metre clear of
  the water drawn under it. On water with a swell a floating body's rise and
  fall is damped towards the surface's own, by the volume's `drag` times what
  stops the ringing dead (1 by default; 0 for none), so a crate on a short
  chop stays in its water. Still water floats things exactly as it did.
- **On a round world the waves are laid about an axis:** a Sea's +Y, a lake's
  own centre. `direction` is on the tangent plane there, as on a flat pool,
  and each wave's fronts are the circles a fixed distance along the ground
  from where it comes from. Its wavelength is the same all over the sphere,
  and near the axis the swell is the flat one. A sea's swell turns with its
  planet.
- **Waves too steep to sum are eased back together.** Where the sum of
  `2π · steepness · amplitude / wavelength` over the waves passes 0.8 the
  surface would fold over itself, so every wave's sideways motion is scaled
  down by the same factor. Heights are never changed.
- **The swell rides the water's level.** `water.setLevel`, a heightfield's
  levels and a sim's surface move the still surface; the waves stand on it.
  They do not shoal: a wave is as high in the shallows as in the deep.
- **A ribbon carries no swell.** A river's surface slopes and turns with its
  course, so there is no plane or sphere to lay waves on: `waves` on a
  `shape = "ribbon"` volume, and `water.setSwell` on one, are refused by name.

**Drawing it.** The mesh stays flat and the shader moves it. `water.surface`
gives the still surface, as before, and a surface shader on it reads the
volume's own waves, the same numbers the solver has, so nothing is typed twice:

```
shader sea {
  stage fragment
  let n = waterSwellNormal(objectPos)
  output color = vec4(litSurface(vec3(0.05, 0.25, 0.35), n), 1)
  output offset = waterSwell(objectPos)
}
```

A node reads the swell of the Water Volume it is or is under, or of the
declared water (lying on it, on a node above it or on the world) whose surface
it is nearest, so a surface drawn where its water is needs nothing more. `water.bindSwell(node,
water)` names another: a camera-following patch of sea parented elsewhere, say.
The surface is drawn at the time the frame's bodies are drawn at, one tick
behind `simTime`, so a boat sits in the water it is drawn in. Leaving the mesh
flat means a swell costs no remeshing and no upload, `water.surfaceChanged`
stays quiet on a sea that only heaves, and the drawn surface is exact at any
mesh density. For anything a script places on the drawn surface itself,
`water.swellAt(water, pos)` is what the shader gives the vertex at `pos`.

**Cost.** Asking where the surface is costs one pass over the waves for a
sea of sines, and a few for steep ones (to find which point of the still
surface has moved over the place asked about): about 0.3 µs and 0.8 µs an ask
with 8 waves. A floating body asks three times a tick (two solver steps and
the splash pass) and a part of an assembly twice, so a thousand crates in an
8-wave sea add about 1.1 ms a tick on sines and 2.6 ms on steep waves, and a
thousand-part raft 0.7 to 1.5 ms. Anything clear of the highest a wave can
stand is known dry from the still surface and asks nothing, so everything
ashore on a world with a wavy sea is free. Water with no waves costs what it
always did. `examples/swell_bench.rs` in `floptle-physics` prints these.

### Not yet

A Water Volume node draws itself as a translucent, tinted, specular volume
sized to its still surface, with **no shoreline softening against terrain and
no depth-based tint from outside** of its own; its waves are drawn by a `.flsl`
surface shader on a mesh of the sea (above). `litSurface(albedo, n)` lights a
wave normal through the engine's sun, shadow and point lights, and `lightDir` /
`lightColor` give a glint the key light's direction and colour (see the shader
reference, §4.4). Underwater is a fog/colour grade, not refraction.

---

## 22b. Scatter: thousands of props from a seed

`scatter.create{...}` declares a rule; the engine places and draws every
instance from it, GPU-instanced, with **no scene node anywhere in it**.

The division of labour is the point. Your generator keeps deciding *what grows
where* — it rolls the species, reads the climate, picks the palette. The engine
decides where each instance stands and draws them all.

```lua
forest = scatter.create{
  asset   = "assets/models/pine.glb",
  seed    = worldSeed,
  center  = planet.pos, radius = planet.radius,   -- a planet's surface
  perChunk = 32, chunk = 24,
  scaleMin = 0.8, scaleMax = 1.6,
  lod = {
    { asset = "assets/models/pine.glb",     distance = 60 },
    { asset = "assets/models/pine_far.glb", distance = 220 },
  },
  fade = 12,
}
```

Leave out `radius` and give `halfX`/`halfZ` instead for a flat region — a
level, an island, a lawn.

### Determinism is the design

Every instance is `hash(seed, chunk, index)` and nothing else. Three things fall
out of that, and all three are requirements rather than conveniences:

- **Walk away and back and the same trees stand in the same places.** A chunk is
  recomputed, never remembered.
- **A multiplayer session never replicates scenery.** Same seed, same chunk,
  same instances, on every machine.
- **"This one is gone" is storable.** An instance id is stable, so a removal set
  is a handful of numbers — not the position of every plant you ever saw.

### Placement and LOD

Props are dropped onto the **real surface**: the engine casts down from above
each one and settles it on whatever is actually there, taking that ground's
normal so a hillside's trees lean with the hill. A prop with no ground under it
is dropped rather than left hanging in the air over a canyon.

**Digging the ground out from under one re-settles it**, because placement was
never remembered in the first place.

A prop keeps the height it settled at, so what it may land on matters:
`settleOn` says. `"static"`, the default, lands on terrain and on anything that
stays put (a building, a floor, a static body) and drops through anything a
body moves or that has moved since play began: a parked rover, a lift, the
player, a crate a script carried. `"terrain"` drops through everything but
terrain, roofs included. `"all"` lands on the first collider of any kind, as
every prop did before the choice existed. When a game knows the ground under
some props has changed, `scatter.resettle(id, instanceId)` or
`scatter.resettle(id, point, radius)` drops them again where they stand: same
id, same roll, no remove and restore. A static piece that moves for the first
time re-drops the props round where it stood by itself.

```lua
scatter.create{ asset = "rock.glb", settleOn = "terrain", ... }
scatter.resettle(rocks, pad.pos, 12)     -- the ship took off: drop what was on it
```

LOD bands **cross-dissolve** rather than switching — the pop at a band boundary
is the thing everyone notices about scatter and nothing else about it. The last
band dissolves out the same way over the source's `fade` distance before its
edge, so the horizon thins instead of stopping at a line. Past that distance an
instance is culled.

### On a body that moves, give the field a `parent`

A region is pinned to the world unless you say otherwise. That is right for a
landscape and wrong for every celestial body: a planet on orbital rails leaves
its own props behind, and at a few hundred units a second it does it in seconds.

```lua
scatter.create{
  parent = "Umunquo",              -- the node the region rides
  center = planet.pos, radius = 107,
  lod = { { asset = "rock.glb", distance = 190 } },
}
```

With a `parent`, the region is expressed relative to that node and follows
whatever it does — an orbit, a parent transform, a floating-origin rebase. It
costs nothing per prop: every id, every position on the surface and every
settled ground height is already stored in the body's own frame, so the body
moving changes one transform and re-rolls nothing. The same rock stays the same
rock, and anything you harvested stays harvested.

`scatter.near` still takes and returns **world** positions — the frame is the
engine's business, not yours.

### The outermost `lod` distance is your budget

`lod` reads as a look — how far you can see rock. It is really the cost knob,
and it is the only one that squares.

That last distance sets how many chunks stay **resident**, as a square sweep
whose side grows with it, and that sweep is walked every frame with a distance
computed for every prop in it. So:

> cost ≈ (far ÷ chunk)² × perChunk, per source, per frame

Halving `far`, or doubling `chunk`, quarters it. `perChunk` is linear and is the
knob to reach for when you want the field thicker or thinner — it is the cheap
one.

Ask, rather than guess:

```lua
local field = scatter.create{ center = planet.pos, radius = 107,
                              chunk = 34, perChunk = 14,
                              lod = { { asset = "rock.glb", distance = 190 } } }

local c = scatter.cost(field)
log(("%d chunks, %d props"):format(c.chunks, c.props))   -- 121 chunks, 1694 props
```

Roughly what to expect: a walkable body wants **tens to a couple of hundred
chunks**, a few thousand props. A field big enough to matter also says so in the
Console the moment you declare it, naming the two numbers that decided it —
you should not have to go looking.

Two things the engine does so a big field degrades instead of stopping:

* Chunks arrive **nearest first**, and only a few hundred props are dropped onto
  the ground per frame. A field coming into view fills in over a few frames from
  where you stand outwards, rather than freezing the one frame it arrives on.
* On a body **smaller than your view distance**, residency saturates at the body.
  Asking to see 700 m of a 214 m planet costs exactly what asking to see 190 m
  costs.
* **Height counts.** A camera high above a region reaches less of it, and one
  higher above the ground than the outermost `lod` distance keeps nothing
  resident at all, so a map zooming out from a planet stops costing scatter
  work instead of re-settling a disc of props under wherever it looks.

### Shadows cost a second drawing

Every prop that casts a sun shadow is drawn twice: once for the camera and
once into the sun's shadow map. A meadow's grass is thousands of cards, and
their shadows are a speckle nobody misses. Two options say which props cast:

* `castShadow = false`: the source's props cast no sun shadow at all. Use it for
  grass, ferns and flowers. They are still lit and still receive shadows.
* `shadowDistance = 60`: past that many metres from the camera, the props cast
  no sun shadow. A tree's shadow matters near the player and is a blur of the
  shadow map's texels far away. 0, the default, casts to the end of the range.

```lua
scatter.create{ asset = "grass.glb", castShadow = false, ... }
scatter.create{ asset = "oak.glb", shadowDistance = 80, ... }
```

`perf.counts().sunMapDraws` and `.sunMapCulled` say what the shadow map drew
and what it left out.

### Harvesting

```lua
-- What is near the tool tip?
local hits = scatter.near(forest, node.pos + node.forward * 2, 2.5)
if hits[1] then
  scatter.remove(forest, hits[1].id)      -- and it stays gone
  inventory.add("wood", hits[1].scale * 4)
end
```

| Call | Does |
| --- | --- |
| `scatter.create{...}` | declare a source; returns its id |
| `scatter.near(id, point, radius)` | instances around a point, nearest first: `{id, distance, pos, scale, param, up, yaw}` |
| `scatter.remove(id, instanceId)` | remove one, permanently |
| `scatter.restore(id [, instanceId])` | put one back, or all of them (regrowth) |
| `scatter.resettle(id, instanceId)` / `scatter.resettle(id, point, radius)` | drop props onto the ground again where they stand, keeping their ids |
| `scatter.removed(id)` | the ids this source has lost — **this** is what you save |
| `scatter.cost(id)` | what it asks for per frame: `{chunks, props, far, chunkSize, perChunk}` |
| `scatter.destroy(id)` | drop the whole source |
| `scatter.setInteractors{ {pos, radius, strength}, ... }` | this script's points that bend props away; `{}` clears them |
| `scatter.instance(id, instanceId)` | one instance by its id, wherever it settled: the row `near` returns (`pos`, `up`, `yaw`, `scale`, `param`, `settled`), or nil once it is removed |
| `scatter.setTint(id, instanceId, {tint, emissive, emissiveStrength, rim, rimStrength})` | one instance drawn in a look of its own over its source's; nil clears it |
| `scatter.clearTints(id)` | every instance back to its source's look |

`param` is a stable per-instance 0..1 you can map to a variant or a yield. It
also rides the albedo, so one species gets a spread of shades without a material
per plant. `up` is the way an instance stands and `yaw` its turn about that, in
radians. An instance id is an exact Lua number, so the `id` `near` hands you is
the one `remove` takes.

### Pointing at one prop

An id is also how a game marks the prop it is aiming at, and finds it again
without a record of its own:

```lua
local target                                   -- the id under the cursor
function update()
  local hits = scatter.near(forest, aimPoint, 1.5)
  local id = hits[1] and hits[1].id
  if id ~= target then
    if target then scatter.setTint(forest, target, nil) end
    if id then scatter.setTint(forest, id, { rim = {1, 0.9, 0.4}, rimStrength = 2 }) end
    target = id
  end
  local prop = target and scatter.instance(forest, target)
  if prop then aimAt = prop.pos end          -- where it stands now
end
```

`setTint` is read when the prop is drawn, so changing it every frame on a
handful of props costs a table write and re-rolls nothing; a source with no
marked props pays nothing. `tint` multiplies the colour the prop is drawn in;
`emissive` and `rim` make it glow, each at strength 1 when only the colour is
named. `scatter.instance` answers with where the prop settled on the ground,
which on a hillside is not where it was rolled; a prop no camera has been near
yet answers with its rolled place and `settled = false`, as `near` does.

### How the props look

A prop draws its model's own look: base colour, vertex colours, texture, surface
maps and glow, as a Mesh node with no Material of its own does. A source can
shade every prop it draws without a material per colour:

```lua
scatter.create{
  asset = "models/rock.glb", seed = 4, center = vec3(0, 0, 0), radius = 300, parent = "Kail",
  tint = { 0.8, 0.6, 0.5 },               -- multiplies the model's own colour
  emissive = { 0.2, 1, 0.6 }, emissiveStrength = 1.5,   -- a glow, over the model's
}
```

`emissiveStrength` without an `emissive` colour lights the props in their own
colours: each takes its model's own glow colour, or glows through its model's
emissive map where it has one, and a model with no glow of its own glows in the
source's `tint`. So `tint = { 0.3, 1, 0.5 }, emissiveStrength = 2` is a field of
green glowing mushrooms, and the same call on a model with glowing caps lights
the caps in the colours they were painted. `emissiveStrength = 0` (the default)
leaves every model's own glow as it was.

A prototype can be a mesh file, a `.prefab.ron` (each of its Mesh nodes drawn at
its place in the prop), or a mesh a script built with `mesh.build`.

### Parting the grass

`scatter.setInteractors` gives the props something to bend away from: the crew
walking through a meadow, a rover's wheels, a ship settling onto a landing pad.
Only a source that gives way bends: `scatter.create{ ..., bend = 1 }` for grass
and flowers, a smaller number for stiffer plants, and nothing (the default, 0)
for rocks and trunks. Each such prop within `radius` of a point, measured
across the ground, leans away from it, its foot staying where it is.
`strength` is how far a prop right beside the point leans (the tangent of the
lean, so `1` lays it over at 45 degrees, times the source's `bend`); it eases to
nothing at the radius. A prop is pushed over at once and straightens over about
a second after the point has moved on.

```lua
function update(dt)
  scatter.setInteractors{
    { pos = crew.pos, radius = 1.2 },                  -- strength defaults to 1
    { pos = rover.pos, radius = 3, strength = 1.5 },
  }
end
```

Each call replaces this script's own list; other scripts keep theirs, so the
crew and each vehicle can set their own. Up to 32 points per script. A point
more than its radius (and at least 2 m) above or below a prop does not touch
it, so a ship flying over does not flatten the field. The points go when the
script's node is destroyed, and every point goes when the scene changes.

### Sources belong to the script that made them

A source goes when the node whose script created it is destroyed, and when that
script is hot-reloaded (the reload makes its own). Tuning a field in `start`
and saving ten times leaves one field, not eleven. Every source goes when the
scene changes.

### Not yet

**No per-instance colliders.** You cannot walk into a scattered tree and a
raycast will not hit one — aim with `scatter.near`, which is a proximity query,
not a ray.

---

## 22d. Weather: wind & lightning

### Wind

A wind is something your game declares and every system can ask about:

```lua
local prevailing = weather.addWind{
  velocity = vec3(6, 0, 1),      -- metres a second
  gust = 0.4,                    -- the speed swings 0.6x to 1.4x…
  gustPeriod = 6,                -- …roughly every six seconds
  turbulence = 0.2, scale = 40,  -- eddies 40 m across
  parent = "Kail",               -- blows in the planet's frame, and turns with it
}

-- A storm cell on top of it: adds to the wind under it, fades out at its edge.
local storm = weather.addWind{ velocity = vec3(0, 0, 18), center = vec3(120, 300, 0), radius = 80, parent = "Kail" }

local v = weather.windAt(player.pos)          -- vec3, every wind there added up
weather.setWind(storm, { gust = 0.9 })        -- change what you name, keep the rest
weather.removeWind(storm)
```

A gust travels downwind at the wind's speed, so it is seen crossing a field
rather than everything moving at once, and eddies drift with the wind. The
field is a pure function of place and time: every machine gets the same answer
and a wind costs nothing until something asks. Every wind goes when the scene
changes.

### Lightning

`weather.bolt(from, to [, { seed, branches, jag }])` gives a bolt as strands to
draw: the main channel from `from` to `to` first, then forks that name it as
`parent`, each with a `width` relative to the channel. The same seed gives the
same bolt on every machine, so a strike the host announces looks the same to
every player.

```lua
local strands = weather.bolt(cloud, ground, { seed = strikeSeed, branches = 4, jag = 0.15 })
function lateUpdate()
  for _, s in ipairs(strands) do
    local p = s.points                 -- x1, y1, z1, x2, y2, z2, ...
    for i = 1, #p - 3, 3 do
      draw.line(p[i], p[i + 1], p[i + 2], p[i + 3], p[i + 4], p[i + 5], 0.8, 0.85, 1)
    end
  end
end
```

Thunder is yours: sound travels about 343 m a second, so the delay is the
distance to the strike over that.

### Not yet

Particles, props and bodies do not read the wind on their own yet; a script
reads `weather.windAt` and applies it. There is no rain, snow or wetness.

---

## 22c. Decals: marks on the world's surfaces

Blood, scorch marks, bullet holes, footprints and paint are pictures laid on a
surface, and `decals.add` lays one. It isn't a node. It lands on the static
geometry under it (level meshes, terrain, Collidable boxes and planes), folds
over edges and into corners, and is lit, shadowed and fogged like the surface
it lies on.

```lua
function onHit(hit)
  decals.add{
    texture = "textures/decals/blood.png",
    pos = vec3(hit.x, hit.y, hit.z),
    normal = vec3(hit.nx, hit.ny, hit.nz),
    size = 0.8,
    rotation = math.random() * math.pi * 2,
  }
end
```

A decal is a box standing on the surface: `size` wide, `height` tall (default
the same as `size`) and `depth` deep (default half the larger of the two).
Everything inside the box takes the picture:

- **Over an edge** the picture carries on down the side, as if folded there. A
  splat that lands near the lip of a ledge wraps the lip, and never hangs in
  the air past it.
- **Into a corner** the picture carries on up the wall. A splat on the floor by
  a wall climbs the wall. It never pokes through.
- **On a curved surface** it follows the curve.
- It never reaches the back of a thin wall or the underside of a ledge. Faces
  turned more than `maxAngle` (default 100°) from `normal` get nothing.

The other options:

| Option | Default | |
| --- | --- | --- |
| `up` | world up | Which way the top of the picture points, flattened onto the surface. |
| `rotation` | 0 | Radians about `normal`, applied after `up`. |
| `color` | `{1, 1, 1}` | Multiplies the picture. |
| `alpha` | 1 | Multiplies the picture's own alpha. |
| `sheetCols`, `sheetRows`, `cell` | 1, 1, 0 | Use one cell of a sheet: six splats in one picture. |
| `layers` | every layer | A layer name or a list: the layer your level is on keeps marks off everything else. |
| `maxAngle` | 100 | Degrees. See above. |

`decals.add` gives back an id, or `nil` when nothing under the box could take
the mark: a spray into the sky, or a sphere or capsule collider, which has no
faces for a decal to lie on.

**Big marks land over a few frames.** Laying a mark costs time in proportion
to the surface under it: a 29 m mark over finely meshed terrain is tens of
milliseconds of work, most of it meshing ground nothing had asked about yet.
So a mark is laid a piece of its box at a time (8 m pieces), and a frame lays
pieces only until about 2 ms is spent. `decals.add` gives back the id at once;
what it could not finish is carried on in later frames, oldest mark first, and
the mark is drawn when it is whole. Ten 29 m marks asked for at once land over
about half a second. `decals.landed(id)` is `true` once the mark is laid,
`false` while it is still being laid, and `nil` when there is no such mark
(removed, trimmed, or it found nothing to lie on). A mark on a world that moves
while it is laid still fits together: each piece is laid where the mark is
then.

```lua
local id = decals.add{ texture = "textures/decals/crater.png", pos = p, normal = n, size = 29 }
-- later
if decals.landed(id) then spawnDust(p) end
```

```lua
local id = decals.add{ texture = "textures/decals/scorch.png", pos = p, normal = n, size = 2 }
decals.set(id, { alpha = 0.5 })     -- fade it; also color = {r, g, b}
decals.remove(id)
decals.clear()
decals.count()
```

**The engine keeps the budget.** It holds 1024 decals, and the oldest goes
when a new one arrives past that. `decals.setMax(n)` changes the budget, up to
65536. `decals.set` and `decals.remove` on a decal that has already gone
answer `false`.

**What they cost.** The decals that share a picture are drawn in pages of 16,
one mesh and one draw a page. Adding, changing or removing a decal rebuilds
only its own page, that frame. `perf.parts()` names the work: `decalLay`
(laying marks that waited), `decalRelay` (laying again marks a dig or arriving ground reached) and
`decalBatches` (rebuilding the pages that changed). `perf.counts().decals` and
`perf.counts().decalTris` are the number in the world and the triangles they
were laid as; `perf.counts().decalsChecked` and `decalsRelaid` are last
frame's marks asked whether their ground moved and marks laid again. Only a
change under a mark lays it again: a dig, or streamed ground arriving under a
mark laid on its stand-in. A mark is laid again a piece at a time within the
frame's budget, and drawn as it was until the new one is whole. A mark is cut to its box at the moment it's added, so on a big
flat floor it's a handful of triangles, and on finely meshed ground it's the
triangles under it, up to 4096.

A mark on terrain that is dug is laid again on the ground there, once the dig's
collision lands; a mark with nothing left under it goes. A mark that rides a
node (`frame`) moves with it. Otherwise decals stay where they were laid: one
on a door that later opens stays in the doorway, so remove it when its surface
changes. Playing again, or switching scene, clears them all.

## 25. Space: orbits, gravity & time-warp

### A map view: `terrain.lodAnchor`

Terrain detail, the switch of a far planet to its plain sphere, and the freezing
of far-away craft all follow the render camera, because the camera is usually
where the player is. A map view breaks that: it moves the one camera thousands
of units off, and the planet under the ship would switch to its sphere and be
remeshed from nothing when the map closes. Name what they should follow instead
while the map is open:

```lua
function openMap()
  terrain.lodAnchor(ship)        -- a node (followed), or a vec3
end
function closeMap()
  terrain.lodAnchor(nil)         -- back to the camera
end
```

It returns the anchor it replaced. A scene swap clears it. The planet switches to
its sphere past 60 body radii from the anchor and back to its meshes inside 42.

Scenes with **Celestial Body** components (Add Component → ☉) put planets and
moons on exact Kepler rails: every tick the engine writes their positions from
orbital elements (stable at any warp — no integration, no drift), and each body
pulls real **µ/r² gravity** with patched-conic dominance: the deepest sphere of
influence containing you is the ONE body that pulls (moon beats planet beats
sun). The root body (empty `parent`) stays where the scene puts it.

```lua
print(space.time())                 -- seconds of celestial time (warp-scaled)
space.warp(50)                      -- rails fast-forward 50×; physics stays 1×

local moon = space.body("Pebble")   -- {name, x,y,z, vx,vy,vz, mu, radius, soi}
print(space.dominant(node.x, node.y, node.z))   -- who owns me here?
local gx, gy, gz = space.gravity(node.x, node.y, node.z)   -- what a body here weighs (inside `radius`: µ·r/R³)

-- The conic your ship is ON around its dominant body (HUD / map readout):
local o = space.elements(node.x, node.y, node.z, node.vx, node.vy, node.vz)
if o then print(o.body, o.periapsis, o.apoapsis, o.period) end
```

`space.elements` returns `{ body, a, e, periapsis, apoapsis, period }` —
`apoapsis`/`period` are absent on an escape trajectory; distances are from the
body **center** (subtract `radius` for altitude). Bodies should be **top-level
nodes** — rails write world positions.

```lua
-- Where a state vector will be dt seconds from now, on its two-body conic:
local px, py, pz, vx, vy, vz =
  space.propagate(rx, ry, rz, sx, sy, sz, body.mu, dt)
```

`space.propagate` is the primitive for **planning** — maneuver nodes and
patched-conic **SOI-encounter** finding are built from it (both live in the
demo's `ship_controller.lua`, not the engine). It converts the `(pos, vel)` you
give into an orbit and evaluates it at `+dt` seconds, exactly and drift-free
(elliptic OR hyperbolic). The state is in **whatever frame you pass** — to walk a
ship's future path you propagate it relative to its attractor, then add where
that attractor itself has moved (`space.bodies()` velocities are world-frame, so
each body's own conic comes from its state minus its parent's). Chain those and
you can march a trajectory across SOI changes — leave a planet, coast in the
star's frame, fall into the next planet's SOI — the whole KSP transfer picture.

**Velocity frames.** A dynamic node's `vx/vy/vz` are measured in its dominant
celestial's carried frame (the SOI you're inside moves, and you move with it) —
so pass them to `space.elements` as-is, and never subtract the dominant body's
world velocity from them. Celestial velocities from `space.bodies()`/`body()`
ARE world-frame — subtracting a parent's from a child's gives the child's
orbital motion (what the map draws). Crossing an SOI boundary re-expresses your
velocity in the new frame automatically, keeping world velocity continuous.
