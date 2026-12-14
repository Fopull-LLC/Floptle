# Volumetric clouds

A **Cloud Layer** gives a scene real clouds with volume: lit by the scene's
sun, shadowing themselves, sitting inside a planet's air, and drawn correctly
from the ground, from inside the layer and from above it. Add one from the
Inspector (**➕ Add Component ▸ Rendering ▸ ☁ Cloud Layer**) or from a script
with `node:setCloudLayer{ … }`.

A scene can hold several layers, one per node: a low cumulus deck, a high
veil of cirrus, a layer of toon puffs. Each has its own settings.

## Two shapes

- **Sphere**: a shell between two altitudes around a body. A layer added to a
  CelestialBody is one, around that body; a layer on any other node can name
  its body with `body = "Planet"`, or be a shell of `radius` around its own
  node. Altitudes are metres over the ground, or shares of the body's
  atmosphere height with `units = "atmosphere"` (the default for a layer made
  on a planet, so the same layer sits in the air of a 900 m planetoid and of an
  Earth-sized world). The shell turns with its body: its weather is
  body-fixed.
- **Plane**: a slab between two heights over a flat world, measured from its
  node. Endless by default, or a rectangle of `size = {x, z}` around the node,
  fading in over `edgeFade` metres from its edge. It stays where the world
  puts it, whatever the floating origin does.

A sphere layer bound to a body **replaces that body's flat cloud deck** (the
CelestialBody's `clouds` setting): the deck is not drawn in its sky and does
not shade its ground while the layer is there. Take the layer off and the deck
comes back. A body with no layer draws its deck exactly as before.

## Weather: with no script, or from a map

With nothing set a layer makes its own weather from `coverage` (how much of
the sky is cloud, 0..1) and `typeBias` (0 stratus, 0.5 cumulus,
1 cumulonimbus), over weather systems `weatherScale` metres across.

Give it a `map` and the game decides where the clouds are. Any texture works:
a PNG, or a `gpu.texture` a compute shader writes (pass its `name`, `"gpu:N"`).
The map is read as stored, not as sRGB colour:

| channel | meaning |
|---|---|
| R | coverage, 0 clear to 1 overcast |
| G | cloud type: 0 stratus, 0.5 cumulus, 1 cumulonimbus |
| B | density: a wetter, darker, heavier cloud |
| A | free: another layer's coverage, or the game's own use |

`coverageChannel = "a"` makes a layer read its coverage from another channel,
so one map drives a cumulus layer from R and a cirrus layer from A.
`coverageRemap`, `typeRemap` and `densityRemap` (`{lo, hi}`: the value that
reads as 0 and the value that reads as 1) let one map drive several layers
differently.

**A plane** reads a plain image over world XZ: `mapSize = {x, z}` metres
across from `mapOrigin = {x, z}`, repeating when `mapTile` is on (and reading
as clear outside the image when it is off).

**A sphere** reads a body-fixed **cube atlas**, `cube3x2`: the six faces of a
cube in two rows, `+X −X +Y` over `−Y +Z −Z`, each face `F` texels square
with a one-texel gutter round it, so the atlas is `3(F+2)` wide and `2(F+2)`
high. On face `f`, the texel at `(a, b)` (each −1..1 across the face, `b`
running down the rows) holds the weather in the body-frame direction:

| face | direction |
|---|---|
| 0 (+X) | `( 1, −b, −a)` |
| 1 (−X) | `(−1, −b,  a)` |
| 2 (+Y) | `( a,  1,  b)` |
| 3 (−Y) | `( a, −1, −b)` |
| 4 (+Z) | `( a, −b,  1)` |
| 5 (−Z) | `(−a, −b, −1)` |

normalised. A gutter texel holds the direction just past its face's edge, so
filtering across a seam reads the neighbouring face's weather and no seam
shows. The engine reads `F` from the texture's width.

A script need not carry the table: `weather.cubeFace(dir)` returns
`face, u, v` for a planet-frame direction, and `weather.cubeDir(face, u, v)`
returns the direction back, so filling a map is a walk over its texels:

```lua
local face, u, v = weather.cubeFace(planet:toLocal(player.position))  -- any length works
local d = weather.cubeDir(4, 0, 0)   -- the middle of the +Z face: vec3(0, 0, 1)
```

## Wind, evolution, and determinism

`wind = {x, y, z}` (metres a second, in the layer's frame: the body's, for a
sphere) carries the shapes along, and `evolution` sets how fast they boil and
change. The engine integrates both on the game's clock into `offset` and
`phase`, so a paused game holds its clouds. A game that drives them itself
(save and load, time warp, lockstep) sets `autoAdvance = false` and writes
`offset` and `phase`: **the same values draw the same clouds.**

## Shape and light

| setting | what it does |
|---|---|
| `shapeScale` | metres across a cloud's base shape (0: one and a half times the layer's thickness) |
| `shapeOctaves` | 1..4 octaves wearing the base shape down |
| `detailScale`, `detailStrength` | the noise that frays the edges, and how much |
| `curl` | a swirl through that detail |
| `density` | how thick the cloud is |
| `edgeSharpness` | 0 soft and wispy, 1 hard toon edges |
| `bottomFlatness` | 0 a rounded base, 1 a flat one |
| `forwardG`, `backG`, `lobeMix` | the two lobes of the light's scattering and the back one's share |
| `silverLining`, `silverSpread` | the bright rim of a cloud in front of the sun |
| `absorption`, `scattering` | how much light the cloud swallows and scatters |
| `powder` | the dark rims of a heap seen away from the sun |
| `multiScatter` | light bouncing deep into thick cloud |
| `ambientTop`, `ambientBottom` | multipliers on the sky's light from above and the ground's from below |
| `tint`, `darkness` | the cloud's colour in full light, and a storm's gloom |
| `lightSteps`, `lightDistance` | the march toward the sun for self-shadowing |
| `maxDistance` | how far the volume is drawn (0: the horizon for a sphere, forty slab-tops for a plane) |

Every scale left at 0 is worked out from the layer's thickness, so the
defaults look like clouds at any size of world.

Clouds are lit by the scene's key light (the sun, or the brightest star in
stars mode). On a planet the sun's light reaches them through the air, so a
low sun turns them orange; the planet's own shadow darkens the night side,
and the air between the camera and the cloud hazes them as it hazes the
ground.

## Reading and writing from a script

```lua
-- a cumulus deck over a flat world
find("Sky"):setCloudLayer{ bottom = 1500, top = 3500, coverage = 0.55, wind = {8, 0, 3} }

-- a planet's weather, from a map a compute shader draws
planet:setCloudLayer{ map = weather.name, coverageRemap = {0.1, 0.9} }
cirrus:setCloudLayer{ body = "Planet", units = "atmosphere", bottom = 0.8, top = 0.85,
                      map = weather.name, coverageChannel = "a", typeBias = 0 }

-- steer it by its numbers
local c = planet:getcomponent("CloudLayer")
c.coverage = 0.8
c.windX = 12
```

`node:getcomponent("CloudLayer")` reads and writes every number, a vector by
its lanes (`windX`, `offsetZ`, `tintR`, `ambientTopG`) and a remap by its ends
(`coverageLo`, `coverageHi`). The text fields `geometry`, `body`, `units` and
`map` read and write there too, spelled as `setCloudLayer` takes them.
`node:removeCloudLayer()` takes the layer off.

## How it is drawn

After the opaque scene, every layer the view crosses is marched once a texel
at half the view's resolution, nearest first, from the camera to the scene's
depth; then each pixel takes the texels around it that saw about its own
distance, so a ridge in front of a cloudy sky keeps its edge, and the clouds
are laid over the frame. Glass and water drawn after show the clouds behind
them, and particles draw over them. So do blended surfaces — a material with
`blend: Blend`, or a shader that blends — such as a beam of light or a glowing
card: they write no depth for the march to stop at, so they are drawn after
the clouds rather than painted over by the cloud behind them. A blended
surface far beyond a deck is drawn over it too, as a particle is. With
`FLOPTLE_GPU_TIMING=1` the two passes report as `clouds` and `cloud upsample`,
and the blended surfaces after them as `blended over clouds`.

How finely the march runs is a graphics setting a game can offer:
`weather.setCloudQuality{ scale = 0.5, steps = 64 }`. `scale` is the share of
the view's size the clouds are marched at (0.125 to 1) and `steps` the
samples along each view ray (4 to 512); both together are most of the clouds'
cost. `weather.cloudQuality()` reads them back. A layer whose weather `map` is
not loaded yet draws nothing until it is.

A sphere layer's rays stop at the body's ground: from outside, where they
meet its nominal radius; from below it — a valley, a basin, a base dug in —
where the scene's depth says the ground is.
